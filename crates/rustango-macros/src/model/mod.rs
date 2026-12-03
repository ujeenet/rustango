//! `#[derive(Model)]`.

pub(crate) mod attrs;
pub(crate) mod fields;
pub(crate) mod from_row;
pub(crate) mod relations;
pub(crate) mod schema;
#[cfg(test)]
mod tests;

use crate::model::attrs::container::{parse_container_attrs, ContainerAttrs, IndexAttr};
use crate::model::attrs::field::parse_field_attrs;
use crate::model::fields::{collect_fields, detect_field, CollectedFields, ColumnEntry};
use crate::model::from_row::from_row_impl_tokens;
use crate::model::relations::{
    fk_pk_access_impl_tokens, generic_fk_accessor_tokens, generic_m2m_accessor_tokens,
    load_related_impl_my_tokens, load_related_impl_sqlite_tokens, load_related_impl_tokens,
    m2m_accessor_tokens, reverse_has_accessor_tokens, reverse_helper_tokens,
    through_accessor_tokens,
};
use crate::model::schema::{capped_index_name, model_impl_tokens};
use crate::rustango_root;
use crate::util::parse::{ident_name, to_snake_case};
use crate::util::types::DetectedKind;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{spanned::Spanned, Data, DeriveInput, Fields};

pub(crate) fn expand(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let root = rustango_root();
    let struct_name = &input.ident;

    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            struct_name,
            "Model can only be derived on structs",
        ));
    };
    let Fields::Named(named) = &data.fields else {
        return Err(syn::Error::new_spanned(
            struct_name,
            "Model requires a struct with named fields",
        ));
    };

    let mut container = parse_container_attrs(input)?;
    let table = container
        .table
        .take()
        .unwrap_or_else(|| to_snake_case(&struct_name.to_string()));
    let model_name = struct_name.to_string();

    let collected = collect_fields(named, &table, struct_name)?;
    if container.temporary {
        check_temporary(
            &container,
            &table,
            collected.soft_delete_column.is_some(),
            struct_name,
        )?;
        // On by default; a temp table gets no permission rows.
        container.permissions = false;
    } else if table.starts_with("tmp_") {
        return Err(syn::Error::new_spanned(
            struct_name,
            format!("the `tmp_` table prefix is kept for `#[rustango(temporary)]` models (got `{table}`); rename the table"),
        ));
    }
    // An explicit `self_pk_column` must name a column of this model.
    let explicit_pks = container
        .reverse_has_relations
        .iter()
        .map(|r| (&r.self_pk_column, r.self_pk_span))
        .chain(
            container
                .generic_has_relations
                .iter()
                .map(|r| (&r.self_pk_column, r.self_pk_span)),
        );
    for (column, span) in explicit_pks {
        if let (Some(column), Some(span)) = (column, span) {
            if !collected.column_entries.iter().any(|c| &c.column == column) {
                return Err(syn::Error::new(
                    span,
                    format!("`self_pk_column = \"{column}\"` names no column of `{model_name}`"),
                ));
            }
        }
    }
    // `reverse_has` / `generic_has` join on the PK column unless they name another.
    if let Some((_, pk_column)) = &collected.primary_key {
        for rel in &mut container.reverse_has_relations {
            rel.self_pk_column.get_or_insert_with(|| pk_column.clone());
        }
        for rel in &mut container.generic_has_relations {
            rel.self_pk_column.get_or_insert_with(|| pk_column.clone());
        }
    }

    // Validate that #[rustango(display = "…")] names a real field.
    if let Some((ref display, span)) = container.display {
        if !collected.field_names.iter().any(|n| n == display) {
            return Err(syn::Error::new(
                span,
                format!("`display = \"{display}\"` does not match any field on this struct"),
            ));
        }
    }
    let display = container.display.map(|(name, _)| name);
    let app_label = container.app.clone();

    // Validate admin field-name lists against declared field names.
    // Note: `list_display` is intentionally NOT validated here. As of
    // v0.32 it may also reference inventory-registered computed
    // fields (via `register_admin_computed!`) whose existence the
    // macro can't see at compile time — they're submitted from any
    // crate that depends on rustango. The runtime list-view resolves
    // unknown names against the inventory + silently drops the
    // truly-bogus ones, which is the cheaper trade-off versus
    // forcing a per-Model attr to opt out.
    if let Some(admin) = &container.admin {
        for (label, list) in [
            ("search_fields", &admin.search_fields),
            ("readonly_fields", &admin.readonly_fields),
            ("list_filter", &admin.list_filter),
        ] {
            if let Some((names, span)) = list {
                for name in names {
                    if !collected.field_names.iter().any(|n| n == name) {
                        return Err(syn::Error::new(
                            *span,
                            format!(
                                "`{label} = \"{name}\"`: \"{name}\" is not a declared field on this struct"
                            ),
                        ));
                    }
                }
            }
        }
        if let Some((pairs, span)) = &admin.ordering {
            for (name, _) in pairs {
                if !collected.field_names.iter().any(|n| n == name) {
                    return Err(syn::Error::new(
                        *span,
                        format!(
                            "`ordering = \"{name}\"`: \"{name}\" is not a declared field on this struct"
                        ),
                    ));
                }
            }
        }
        if let Some((groups, span)) = &admin.fieldsets {
            for (_, fields) in groups {
                for name in fields {
                    if !collected.field_names.iter().any(|n| n == name) {
                        return Err(syn::Error::new(
                            *span,
                            format!(
                                "`fieldsets`: \"{name}\" is not a declared field on this struct"
                            ),
                        ));
                    }
                }
            }
        }
    }
    if let Some(audit) = &container.audit {
        if let Some((names, span)) = &audit.track {
            for name in names {
                if !collected.field_names.iter().any(|n| n == name) {
                    return Err(syn::Error::new(
                        *span,
                        format!(
                            "`audit(track = \"{name}\")`: \"{name}\" is not a declared field on this struct"
                        ),
                    ));
                }
            }
        }
    }

    // Issue #291 / T2.5 — validate each `default_order` column name
    // against the model's collected fields. Typos fail at macro-expand
    // time, not at the database.
    for (col, _desc, span) in &container.default_order {
        if !collected.field_names.iter().any(|n| n == col) {
            return Err(syn::Error::new(
                *span,
                format!(
                    "`default_order = \"...\"`: \"{col}\" is not a declared field on this struct"
                ),
            ));
        }
    }

    check_known_columns(&container.indexes, &container.get_latest_by, &collected)?;

    // Build the audit_track list for ModelSchema: None when no audit attr,
    // Some(empty) when audit present without track, Some(names) when explicit.
    let audit_track_names: Option<Vec<String>> = container.audit.as_ref().map(|audit| {
        audit
            .track
            .as_ref()
            .map(|(names, _)| names.clone())
            .unwrap_or_default()
    });

    // The upsert conflict target: a container-level composite unique,
    // never a field `index(unique)` or a partial index PG can't target.
    let upsert_unique: Option<Vec<String>> = container
        .indexes
        .iter()
        .find(|i| i.unique && i.where_clause.is_none() && !i.columns.is_empty())
        .map(|i| i.columns.clone());

    // Merge field-level indexes into the container's index list.
    let mut all_indexes: Vec<IndexAttr> = container.indexes;
    for field in &named.named {
        let ident = field.ident.as_ref().expect("named");
        // The same default column as `process_field` (#1937).
        let col = ident_name(ident);
        // Re-parse field attrs to check for index flag
        if let Ok(fa) = parse_field_attrs(field) {
            if fa.index {
                let col_name = fa.column.clone().unwrap_or_else(|| col.clone());
                let auto_name = capped_index_name(if fa.index_unique {
                    format!("{table}_{col_name}_uq_idx")
                } else {
                    format!("{table}_{col_name}_idx")
                });
                all_indexes.push(IndexAttr {
                    span: field.span(),
                    name: fa.index_name.or(Some(auto_name)),
                    columns: vec![col_name],
                    unique: fa.index_unique,
                    method: fa.index_method,
                    where_clause: None,
                    include: Vec::new(),
                });
            }
        }
    }
    // An unbounded String is LONGTEXT on MySQL, which no key can hold (1170, #2575).
    for field in &named.named {
        let Ok(fa) = parse_field_attrs(field) else {
            continue;
        };
        let Ok(det) = detect_field(field, &fa) else {
            continue;
        };
        if det.kind != DetectedKind::String || fa.max_length.is_some() {
            continue;
        }
        let col = fa
            .column
            .clone()
            .unwrap_or_else(|| ident_name(field.ident.as_ref().expect("named")));
        // MySQL indexes every foreign-key column too.
        let relation = det.fk_inner.is_some() || fa.fk.is_some() || fa.o2o.is_some();
        if fa.primary_key
            || fa.unique
            || relation
            || all_indexes.iter().any(|i| i.columns.contains(&col))
        {
            return Err(syn::Error::new_spanned(
                field,
                "a primary-key, unique, indexed or foreign-key `String` needs \
                 `max_length`: MySQL cannot index an unbounded (LONGTEXT) column",
            ));
        }
    }

    let model_impl = model_impl_tokens(
        struct_name,
        &model_name,
        &table,
        display.as_deref(),
        app_label.as_deref(),
        container.admin.as_ref(),
        &container.default_order,
        &collected.field_schemas,
        collected.soft_delete_column.as_deref(),
        container.permissions,
        audit_track_names.as_deref(),
        &container.m2m,
        &all_indexes,
        &container.checks,
        &container.excludes,
        &container.composite_fks,
        &container.generic_fks,
        container.scope.as_deref(),
        container.access.as_deref(),
        container.is_view,
        container.verbose_name.as_deref(),
        container.verbose_name_plural.as_deref(),
        container.managed,
        container.base_manager_name.as_deref(),
        container.order_with_respect_to.as_deref(),
        container.proxy,
        container.temporary,
        &container.required_db_features,
        container.required_db_vendor.as_deref(),
        container.default_related_name.as_deref(),
        container.db_table_comment.as_deref(),
        container
            .get_latest_by
            .as_ref()
            .map(|(c, d, _)| (c.as_str(), *d)),
        &container.extra_permissions,
        &container.default_permissions,
        &container.global_scopes,
        &container.reverse_has_relations,
        &container.generic_has_relations,
    );
    let module_ident = column_module_ident(struct_name);
    let column_consts = column_const_tokens(&module_ident, &collected.column_entries);
    let audited_fields: Option<Vec<&ColumnEntry>> = container.audit.as_ref().map(|audit| {
        let track_set: Option<std::collections::HashSet<&str>> = audit
            .track
            .as_ref()
            .map(|(names, _)| names.iter().map(String::as_str).collect());
        collected
            .column_entries
            .iter()
            .filter(|c| {
                track_set
                    .as_ref()
                    .map_or(true, |s| s.contains(c.name.as_str()))
            })
            .collect()
    });
    let inherent_impl = inherent_impl_tokens(
        struct_name,
        &collected,
        collected.primary_key.as_ref(),
        &column_consts,
        audited_fields.as_deref(),
        upsert_unique.as_deref(),
        &container.manager_fns,
    );
    let column_module = column_module_tokens(&module_ident, struct_name, &collected.column_entries);
    let from_row_impl = from_row_impl_tokens(
        struct_name,
        &collected.from_row_inits,
        &collected.from_row_inits_my,
    );
    // A temp model adds no reverse accessors to its FK targets.
    let reverse_helpers = if container.temporary {
        quote!()
    } else {
        reverse_helper_tokens(
            struct_name,
            &collected.fk_relations,
            container.default_related_name.as_deref(),
        )?
    };
    // A real table cannot reference a connection-local one.
    let fk_to_temp_guards: Vec<TokenStream2> = if container.temporary {
        Vec::new()
    } else {
        collected
            .fk_relations
            .iter()
            .map(|rel| {
                let parent = &rel.parent_type;
                quote! {
                    const _: () = ::core::assert!(
                        !<#parent as #root::__rt::core::Model>::SCHEMA.temporary,
                        "a foreign key cannot point at a `temporary` model",
                    );
                }
            })
            .collect()
    };
    // The registry never lists a temp model, so migrations, admin and the
    // other registry walkers never see it.
    let registration = if container.temporary {
        quote!()
    } else {
        quote! {
            #root::__rt::core::inventory::submit! {
                // `module_path!()` evaluates at the registration site,
                // so a Model declared in `crate::blog::models` records
                // `"<crate>::blog::models"` and `resolved_app_label()`
                // can infer "blog" without an explicit attribute.
                #root::__rt::core::ModelEntry::new(
                    <#struct_name as #root::__rt::core::Model>::SCHEMA,
                    ::core::module_path!(),
                )
                .with_audited(
                    <#struct_name as #root::__rt::core::Model>::__rustango_audited_update,
                    <#struct_name as #root::__rt::core::Model>::__rustango_audited_delete,
                )
                .with_audited_create(<#struct_name as #root::__rt::core::Model>::__rustango_audited_create)
                .with_audited_update_record(
                    <#struct_name as #root::__rt::core::Model>::__rustango_audited_update_record,
                )
                .with_audited_cascade(<#struct_name as #root::__rt::core::Model>::__rustango_audited_cascade)
            }
        }
    };
    let m2m_accessors = m2m_accessor_tokens(struct_name, &container.m2m);
    let generic_m2m_accessors = generic_m2m_accessor_tokens(struct_name, &container.generic_m2m);
    // Issue #817 — `#[rustango(through(...))]` accessors.
    let through_accessors = through_accessor_tokens(struct_name, &container.through_relations);
    // Issue #830 — `#[rustango(reverse_has(...))]` static accessors.
    let reverse_has_accessors = reverse_has_accessor_tokens(
        struct_name,
        &container.reverse_has_relations,
        &collected.column_entries,
    );
    let generic_fk_accessors = generic_fk_accessor_tokens(
        struct_name,
        &container.generic_fks,
        &collected.column_entries,
    );

    Ok(quote! {
        #model_impl
        #inherent_impl
        #from_row_impl
        #column_module
        #reverse_helpers
        #m2m_accessors
        #generic_m2m_accessors
        #through_accessors
        #reverse_has_accessors
        #generic_fk_accessors
        #( #fk_to_temp_guards )*

        #registration
    })
}

/// What `#[rustango(temporary)]` refuses: a connection-local table takes no
/// part in migrations, the registry, auditing or tenancy, and needs a name
/// that cannot clash with a real table or be cut by PostgreSQL.
pub(crate) fn check_temporary(
    c: &ContainerAttrs,
    table: &str,
    soft_delete: bool,
    span: &syn::Ident,
) -> syn::Result<()> {
    let clashes = [
        ("view", c.is_view),
        ("managed = false", !c.managed),
        ("proxy", c.proxy),
        ("scope", c.scope.is_some()),
        ("m2m", !c.m2m.is_empty() || !c.generic_m2m.is_empty()),
        ("audit", c.audit.is_some()),
        ("soft_delete", soft_delete),
        ("generic_fk", !c.generic_fks.is_empty()),
        ("fk_composite", !c.composite_fks.is_empty()),
    ];
    if let Some((attr, _)) = clashes.iter().find(|(_, on)| *on) {
        return Err(syn::Error::new_spanned(
            span,
            format!("`temporary` cannot be combined with `{attr}`"),
        ));
    }
    if !table.starts_with("tmp_") {
        return Err(syn::Error::new_spanned(
            span,
            format!("a `temporary` model's table must start with `tmp_` (got `{table}`); set `table = \"tmp_…\"`"),
        ));
    }
    if table.len() > 63 {
        return Err(syn::Error::new_spanned(
            span,
            format!("temporary table `{table}` is longer than 63 bytes, which PostgreSQL cuts"),
        ));
    }
    Ok(())
}

/// An index or `get_latest_by` name that is no column of the model is a
/// compile error; an expression index such as `lower(email)` is not checked.
pub(crate) fn check_known_columns(
    indexes: &[IndexAttr],
    get_latest_by: &Option<(String, bool, proc_macro2::Span)>,
    collected: &CollectedFields,
) -> syn::Result<()> {
    let is_column = |c: &str| collected.column_entries.iter().any(|e| e.column == c);
    // Only plain names: an expression index such as `lower(email)` is legal.
    let plain = |c: &str| c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    let mut found: Vec<(proc_macro2::Span, String)> = Vec::new();
    for idx in indexes {
        for col in idx.columns.iter().filter(|c| plain(c) && !is_column(c)) {
            found.push((
                idx.span,
                format!("index column `{col}` is not a column of this model; its DDL will fail"),
            ));
        }
    }
    if let Some((col, _, span)) = get_latest_by {
        if !is_column(col) && !collected.field_names.iter().any(|n| n == col) {
            found.push((
                *span,
                format!("`get_latest_by`: `{col}` is not a field of this model"),
            ));
        }
    }
    let mut errors = found
        .into_iter()
        .map(|(span, note)| syn::Error::new(span, note));
    let Some(mut first) = errors.next() else {
        return Ok(());
    };
    first.extend(errors);
    Err(first)
}

pub(crate) fn inherent_impl_tokens(
    struct_name: &syn::Ident,
    fields: &CollectedFields,
    primary_key: Option<&(syn::Ident, String)>,
    column_consts: &TokenStream2,
    audited_fields: Option<&[&ColumnEntry]>,
    upsert_unique: Option<&[String]>,
    manager_fns: &[syn::Ident],
) -> TokenStream2 {
    let root = rustango_root();
    // `save_if`'s `expected`, typed as the column's value, as a `SqlValue`.
    let expected_value = quote! {
        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
            ::core::convert::Into::<C::Value>::into(expected)
        )
    };

    // `insert_pool(&Pool)` — v0.23.0-batch9. Non-audited models only
    // (audit-on-connection over &Pool needs a bi-dialect transaction
    // helper, deferred). Two body shapes:
    // - has_auto: build InsertQuery skipping Auto::Unset columns,
    //   request Auto cols in `returning`, dispatch via
    //   `insert_returning_pool`, then on the returned `PgRow` /
    //   `MySqlAutoId(id)` enum — pull each Auto field from the PG
    //   row OR drop the single i64 into the first Auto field on MySQL
    //   (multi-Auto models on MySQL error at runtime since
    //   `LAST_INSERT_ID()` only reports one)
    // - non-Auto: build InsertQuery with explicit columns/values and
    //   call `insert_pool` (no returning needed)
    // pool_insert_method body for the audited Auto-PK case is moved
    // to after audit_pair_tokens / audit_pk_to_string (they live
    // ~150 lines below). This block keeps the non-audited and
    // non-Auto branches in place — the audited Auto-PK arm is
    // computed below and merged via the dispatch helper variable.
    let pool_insert_method = if audited_fields.is_some() && !fields.has_auto {
        // Audited models with explicit (non-Auto) PKs go through
        // the non-Auto insert path below — the audit emit is one
        // round-trip after the INSERT inside the same tx via
        // audit::save_one_with_audit? No, INSERT semantics
        // differ. For non-Auto PK + audited, route through a
        // dedicated insert + audit emit on the same tx, but defer
        // the macro emission to the audit-bundle-aware block below
        // — this `quote!()` placeholder gets overwritten there.
        quote!()
    } else if audited_fields.is_some() && fields.has_auto {
        // Audited Auto-PK insert_pool — assembled after the audit
        // bundles. Placeholder; real emission below.
        quote!()
    } else if fields.has_auto {
        let pushes = &fields.insert_pushes;
        // A row not inserted was never saved, so a Rust-filled value must not stay (#1937).
        let filled = &fields.rust_filled_idents;
        let was_unset: Vec<syn::Ident> = filled
            .iter()
            .map(|i| quote::format_ident!("__{}_was_unset", ident_name(i)))
            .collect();
        let insert_or_ignore_call = quote! {
            #( let #was_unset = matches!(&self.#filled, #root::__rt::sql::Auto::Unset); )*
            let mut _columns: ::std::vec::Vec<&'static str> =
                ::std::vec::Vec::new();
            let mut _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                ::std::vec::Vec::new();
            #( #pushes )*
            let _query = #root::__rt::core::InsertQuery::new(
                <Self as #root::__rt::core::Model>::SCHEMA,
                _columns,
                _values,
            );
            let _result = #root::__rt::sql::insert_or_ignore(pool, &_query).await;
            if !matches!(_result, ::core::result::Result::Ok(true)) {
                #( if #was_unset { self.#filled = #root::__rt::sql::Auto::Unset; } )*
            }
            _result
        };
        // When every `Auto<T>` field is filled Rust-side
        // (`default_uuid_v7`, issue #823), there is no column to read
        // back from the database — `returning_cols` is empty. Route
        // through plain `insert_pool` instead of
        // `insert_returning_pool` to skip the redundant RETURNING /
        // LAST_INSERT_ID round-trip.
        if fields.returning_cols.is_empty() {
            quote! {

                /// Eloquent `Model::insertOrIgnore()` — same shape
                /// as the auto-PK branch above. Returns `Ok(true)`
                /// when inserted, `Ok(false)` when a conflict caused
                /// the INSERT to silently skip.
                ///
                /// # Errors
                /// As [`Self::insert`].
                pub async fn insert_or_ignore(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                    #insert_or_ignore_call
                }
            }
        } else {
            quote! {

                /// Eloquent `Model::insertOrIgnore()` — INSERT this
                /// row or silently skip on unique-constraint
                /// violation. Returns `Ok(true)` when a row was
                /// inserted, `Ok(false)` when a conflict caused the
                /// INSERT to silently skip.
                ///
                /// **Caveat on auto-PK models**: when the row is
                /// skipped (conflict), this instance's `Auto<T>`
                /// fields stay `Unset` — no PK is back-populated
                /// because the server didn't auto-assign one. For
                /// "insert then read back the PK or the existing
                /// row's PK", use the `upsert` family or
                /// `get_or_create`.
                ///
                /// # Errors
                /// As [`Self::insert`].
                pub async fn insert_or_ignore(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                    #insert_or_ignore_call
                }
            }
        }
    } else {
        let insert_columns = &fields.insert_columns;
        let insert_values = &fields.insert_values;
        quote! {

            /// Eloquent `Model::insertOrIgnore()` — INSERT this row
            /// or silently skip on unique-constraint violation. Maps
            /// to per-dialect "INSERT ... DO NOTHING on conflict":
            /// PG `INSERT … ON CONFLICT DO NOTHING`, SQLite
            /// `INSERT … ON CONFLICT DO NOTHING` (3.24+), MySQL an
            /// `ON DUPLICATE KEY UPDATE` that leaves the row as is.
            ///
            /// Returns `Ok(true)` when a row was inserted,
            /// `Ok(false)` when a conflict caused the INSERT to
            /// silently skip.
            ///
            /// Use for "create-if-absent" patterns where you don't
            /// need the row back. For "find-or-create with the row
            /// returned", use the queryset-level
            /// `crate::sql::get_or_create` free function.
            ///
            /// # Errors
            /// As [`Self::insert`], plus any dialect-specific
            /// translation error from the ConflictClause writer.
            pub async fn insert_or_ignore(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                let _query = #root::__rt::core::InsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    ::std::vec![ #( #insert_columns ),* ],
                    ::std::vec![ #( #insert_values ),* ],
                );
                #root::__rt::sql::insert_or_ignore(pool, &_query).await
            }
        }
    };

    // The tracked (column, JSON value) pairs, spliced only into
    // `__rustango_audit_pairs`. Empty when the model isn't audited.
    let audit_pair_tokens: Vec<TokenStream2> = audited_fields
        .map(|tracked| {
            tracked
                .iter()
                .map(|c| {
                    let column_lit = c.column.as_str();
                    let ident = &c.ident;
                    quote! {
                        (
                            #column_lit,
                            #root::__rt::core::__json_value(&self.#ident),
                        )
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let audit_pk_to_string = if let Some((pk_ident, _)) = primary_key {
        if fields.pk_is_auto {
            quote!(self.#pk_ident.get().map(|v| ::std::format!("{}", v)).unwrap_or_default())
        } else {
            quote!(::std::format!("{}", &self.#pk_ident))
        }
    } else {
        quote!(::std::string::String::new())
    };
    // `__rustango_audit_entry`: the one place a snapshot `PendingEntry`
    // is built, so every audited write path records the same shape.
    let delete_audited_body = if primary_key.is_some() {
        quote! {
            ::std::boxed::Box::pin(#root::__rt::audit::delete_many_with_audit::<Self>(
                pool,
                query,
                |_r: &Self| _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete),
            ))
        }
    } else {
        quote! {
            let _ = (pool, query);
            ::std::boxed::Box::pin(async {
                ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                    table: <Self as #root::__rt::core::Model>::SCHEMA.table,
                })
            })
        }
    };
    let cascade_audited_body = if primary_key.is_some() {
        quote! {
            ::std::boxed::Box::pin(#root::__rt::audit::cascade_rows::<Self>(
                tx,
                <Self as #root::__rt::core::Model>::SCHEMA,
                rows,
                |_r: &Self| _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete),
            ))
        }
    } else {
        quote! {
            let _ = (tx, rows);
            ::std::boxed::Box::pin(async {
                ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                    table: <Self as #root::__rt::core::Model>::SCHEMA.table,
                })
            })
        }
    };
    let update_audited_body = if primary_key.is_some() {
        quote! {
            ::std::boxed::Box::pin(#root::__rt::audit::update_many_with_audit::<Self>(
                pool,
                query,
                move |_r: &Self| _r.__rustango_audit_entry(op),
            ))
        }
    } else {
        quote! {
            let _ = (pool, query, op);
            ::std::boxed::Box::pin(async {
                ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                    table: <Self as #root::__rt::core::Model>::SCHEMA.table,
                })
            })
        }
    };
    let audit_entry_method = if audited_fields.is_some() {
        let pairs = audit_pair_tokens.iter();
        let pk_str = audit_pk_to_string.clone();
        quote! {
            /// This row's tracked `(column, value)` pairs.
            #[doc(hidden)]
            pub fn __rustango_audit_pairs(
                &self,
            ) -> ::std::vec::Vec<(&'static str, #root::__rt::serde_json::Value)> {
                ::std::vec![ #( #pairs ),* ]
            }

            /// This row's audit PK.
            #[doc(hidden)]
            pub fn __rustango_audit_pk(&self) -> ::std::string::String {
                #pk_str
            }

            /// Snapshot audit entry for `operation` on this row.
            #[doc(hidden)]
            pub fn __rustango_audit_entry(
                &self,
                operation: #root::__rt::audit::AuditOp,
            ) -> #root::__rt::audit::PendingEntry {
                #root::__rt::audit::PendingEntry {
                    entity_table: <Self as #root::__rt::core::Model>::SCHEMA.table,
                    entity_pk: self.__rustango_audit_pk(),
                    operation,
                    source: #root::__rt::audit::current_source(),
                    changes: #root::__rt::audit::snapshot_changes(&self.__rustango_audit_pairs()),
                }
            }

            /// Audited bulk `UPDATE`, behind `Model::__rustango_audited_update`.
            #[doc(hidden)]
            pub fn __rustango_update_audited<'a>(
                pool: &'a #root::__rt::sql::Pool,
                query: &'a #root::__rt::core::UpdateQuery,
                op: #root::__rt::audit::AuditOp,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<u64, #root::__rt::sql::ExecError>,
                > + ::core::marker::Send + 'a,
            >> {
                #update_audited_body
            }

            /// Audited `create` entry for a new row, behind `Model::__rustango_audited_create`.
            #[doc(hidden)]
            pub fn __rustango_create_audited<'a, 't>(
                tx: &'a mut #root::__rt::sql::PoolTx<'t>,
                pk: #root::__rt::core::SqlValue,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
                > + ::core::marker::Send + 'a,
            >> {
                ::std::boxed::Box::pin(#root::__rt::audit::record_create::<Self>(
                    tx,
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    pk,
                    |_r: &Self| _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Create),
                ))
            }

            /// Audited one-row `update` entry, behind `Model::__rustango_audited_update_record`.
            #[doc(hidden)]
            pub fn __rustango_update_record_audited<'a, 't>(
                tx: &'a mut #root::__rt::sql::PoolTx<'t>,
                pk: #root::__rt::core::SqlValue,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
                > + ::core::marker::Send + 'a,
            >> {
                ::std::boxed::Box::pin(#root::__rt::audit::record_update::<Self>(
                    tx,
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    pk,
                    |_r: &Self| _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Update),
                ))
            }

            /// Rows an FK cascade will delete, behind `Model::__rustango_audited_cascade`.
            #[doc(hidden)]
            pub fn __rustango_cascade_audited<'a, 't>(
                tx: &'a mut #root::__rt::sql::PoolTx<'t>,
                rows: #root::__rt::core::WhereExpr,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<
                        ::std::vec::Vec<(#root::__rt::core::SqlValue, #root::__rt::audit::PendingEntry)>,
                        #root::__rt::sql::ExecError,
                    >,
                > + ::core::marker::Send + 'a,
            >> {
                #cascade_audited_body
            }

            /// Audited bulk `DELETE`, behind `Model::__rustango_audited_delete`.
            #[doc(hidden)]
            pub fn __rustango_delete_audited<'a>(
                pool: &'a #root::__rt::sql::Pool,
                query: &'a #root::__rt::core::DeleteQuery,
            ) -> ::std::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::core::result::Result<u64, #root::__rt::sql::ExecError>,
                > + ::core::marker::Send + 'a,
            >> {
                #delete_audited_body
            }
        }
    } else {
        quote!()
    };
    // Builds `_audit_entry`; `written` is the soft-delete column's new
    // value, recorded in place of the stale `self` field.
    let make_entry = |op_path: TokenStream2, written: Option<TokenStream2>| -> TokenStream2 {
        if let (Some(v), Some(col)) = (written, fields.soft_delete_column.as_deref()) {
            quote! {
                let mut _audit_entry = self.__rustango_audit_entry(#op_path);
                _audit_entry.set_tracked(#col, #v);
            }
        } else {
            quote!(let _audit_entry = self.__rustango_audit_entry(#op_path);)
        }
    };
    let soft_deleted_json = quote!(#root::__rt::serde_json::to_value(&_now)
        .unwrap_or(#root::__rt::serde_json::Value::Null));
    let restored_json = quote!(#root::__rt::serde_json::Value::Null);
    // `&Pool` update runner for soft_delete / restore: one tx with the
    // audit row when audited, a plain UPDATE otherwise.
    let make_pool_update = |op_path: TokenStream2, written: TokenStream2| -> TokenStream2 {
        if audited_fields.is_some() {
            let entry = make_entry(op_path, Some(written));
            quote! {
                #entry
                #root::__rt::audit::save_one_with_audit(pool, &_query, &_audit_entry).await
            }
        } else {
            quote!(#root::__rt::sql::update_pool(pool, &_query).await)
        }
    };
    let pool_softdelete_run = make_pool_update(
        quote!(#root::__rt::audit::AuditOp::SoftDelete),
        soft_deleted_json,
    );
    let pool_restore_run =
        make_pool_update(quote!(#root::__rt::audit::AuditOp::Restore), restored_json);

    // `save_pool(&Pool)` — emitted for every model with a PK. The
    // audited `save_pool` is built below on the diff path; both share
    // `save_partial_methods`, which differ only in how they run `_query`.
    let save_ret = quote!(::core::result::Result<u64, #root::__rt::sql::ExecError>);
    let save_keep = quote!(matches!(_saved, ::core::result::Result::Ok(n) if n > 0));
    let save_partial_methods = |pk_ident: &syn::Ident,
                                pk_column_lit: &str,
                                run: TokenStream2|
     -> TokenStream2 {
        let assignments = &fields.update_assignments;
        // Pushed in step with `update_assignments`: one column each.
        let assignment_cols = &fields.upsert_update_columns;
        let require_pk = require_pk_tokens(&root, pk_ident, fields.pk_is_auto);
        let write = restore_auto_now_unless(
            &fields.auto_now_idents,
            &save_ret,
            &save_keep,
            &quote! {
                #require_pk
                // Build only the wanted assignments, so an unnamed
                // `auto_now` field is not stamped.
                let mut _filtered: ::std::vec::Vec<#root::__rt::core::Assignment> =
                    ::std::vec::Vec::with_capacity(_wanted_cols.len());
                #(
                    if _wanted_cols.contains(#assignment_cols) {
                        _filtered.push(#assignments);
                    }
                )*
                if _filtered.is_empty() {
                    // All field names valid, but they all map to
                    // non-assignable slots (PK column, computed/
                    // virtual fields, relations without an
                    // assignment). Same no-op as an empty list.
                    #root::__rt::tracing::warn!(
                        target: "rustango::save_partial",
                        model = _schema.name,
                        "save_partial: every named field maps to a non-assignable column — no-op"
                    );
                    return ::core::result::Result::Ok(0);
                }
                let _query = #root::__rt::core::UpdateQuery::new(
                    _schema,
                    _filtered,
                    #root::__rt::core::WhereExpr::Predicate(#root::__rt::core::Filter::new(
                        #pk_column_lit,
                        #root::__rt::core::Op::Eq,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#pk_ident)
                        ),
                    )),
                );
                let _saved = { #run };
                _saved.and_then(#root::__rt::sql::__macro_internals::row_saved)
            },
        );
        quote! {
            /// Save (UPDATE) only the listed Rust-side fields,
            /// leaving every other column untouched. Issue #66.
            ///
            /// `fields` are Rust-side struct field names; the macro
            /// resolves each to its SQL column. Unknown field
            /// names return [`#root::core::QueryError::UnknownField`]
            /// wrapped in `ExecError::Query`. An empty list is a
            /// no-op (returns `Ok(())` and logs a `tracing::warn!`).
            /// On an audited model the audit diff covers only these fields.
            ///
            /// Use this when:
            /// * you only mutated a couple of fields on a wide row
            ///   (avoid re-writing every column on every save), or
            /// * two writers diverged after their initial read and
            ///   you want to preserve the other writer's changes to
            ///   columns you didn't touch.
            ///
            /// Auto-PK models with an unset PK, and a PK with no row,
            /// return `RowNotFound` as [`Self::save`] does — `save_partial` is an
            /// UPDATE-only path. Call [`Self::insert`]
            /// (or [`Self::save`] which dispatches based on
            /// PK state) for the INSERT case.
            ///
            /// # Errors
            /// As [`Self::save`], plus `UnknownField` for
            /// unknown field names.
            pub async fn save_partial(
                &mut self,
                fields: &[&str],
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                if fields.is_empty() {
                    #root::__rt::tracing::warn!(
                        target: "rustango::save_partial",
                        model = <Self as #root::__rt::core::Model>::SCHEMA.name,
                        "save_partial called with empty field list — no-op"
                    );
                    return ::core::result::Result::Ok(0);
                }
                let _schema = <Self as #root::__rt::core::Model>::SCHEMA;
                // Validate field names against the schema.
                let mut _wanted_cols: ::std::collections::HashSet<&'static str> =
                    ::std::collections::HashSet::with_capacity(fields.len());
                for f in fields {
                    match _schema.field(f) {
                        ::core::option::Option::Some(fs) => {
                            _wanted_cols.insert(fs.column);
                        }
                        ::core::option::Option::None => {
                            return ::core::result::Result::Err(
                                #root::__rt::sql::ExecError::Query(
                                    #root::__rt::core::QueryError::UnknownField {
                                        model: _schema.name,
                                        field: (*f).to_owned(),
                                    }
                                )
                            );
                        }
                    }
                }
                #write
            }

            /// Typed-column counterpart of [`Self::save_partial`] —
            /// issue #67. `fields` is a tuple of [`Column`]
            /// constants whose `Model` matches `Self`; typos and
            /// model mismatches surface at *compile time*
            /// (`Author::name` inside a `Post::save_partial_typed`
            /// call is a type error, no runtime check).
            ///
            /// ```ignore
            /// post.save_partial_typed((Post::title, Post::slug), &pool).await?;
            /// ```
            ///
            /// Lowers to [`Self::save_partial`] under the hood — the
            /// tuple is reduced to a `&[&str]` slice of Rust-side
            /// field names and forwarded.
            ///
            /// [`Column`]: #root::core::Column
            ///
            /// # Errors
            /// As [`Self::save_partial`].
            pub async fn save_partial_typed<
                L: #root::__rt::core::TypedFieldList<Self>,
            >(
                &mut self,
                fields: L,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _names = fields.rust_field_names();
                let _refs: ::std::vec::Vec<&str> =
                    _names.iter().copied().collect();
                self.save_partial(&_refs, pool).await
            }
        }
    };
    let pool_save_method = if let Some((pk_ident, pk_col)) = primary_key {
        let pk_column_lit = pk_col.as_str();
        if audited_fields.is_some() {
            quote!()
        } else {
            let partial = save_partial_methods(
                pk_ident,
                pk_column_lit,
                quote!(#root::__rt::sql::update_pool(pool, &_query).await),
            );
            quote! {
                /// Save this row to its table against either backend.
                /// `INSERT` when the `Auto<T>` PK is `Unset`, else
                /// `UPDATE` keyed on the PK; global scopes do not apply.
                /// A PK with no row is `RowNotFound`: use `insert` for a new row.
                ///
                /// # Errors
                /// As [`Self::save`].
                pub async fn save(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    self.__rustango_save_exec(pool).await
                }

                /// [`Self::save`], but only while `column` still holds
                /// `expected` — the value read with the row, such as
                /// `Post::updated_at`. `Ok(0)` when another write changed it
                /// first, or the row is gone: nothing is written, and the
                /// caller reloads. A `NULL` `expected` matches `IS NULL`.
                ///
                /// # Errors
                /// `RowNotFound` for an `Unset` PK; otherwise as [`Self::save`].
                pub async fn save_if<C: #root::__rt::core::Column<Model = Self>>(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                    column: C,
                    expected: impl ::core::convert::Into<C::Value>,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    self.__rustango_save_if_exec(pool, column, #expected_value).await
                }

                #partial
            }
        }
    } else {
        quote!()
    };

    // Audited `insert_pool` (overrides the placeholder set higher up
    // in the function). v0.23.0-batch22 — both Auto-PK and non-Auto-PK
    // audited models get insert_pool routing through
    // audit::insert_one_with_audit (per-backend tx wraps INSERT
    // + auto-PK readback + audit emit). Snapshot-style audit (the
    // PendingEntry's `changes` carries post-write field values).
    let pool_insert_method = if audited_fields.is_some() {
        if let Some(_) = primary_key {
            // Rust-filled Auto PKs (`default_uuid_v7`) leave the list empty (#1934).
            let returning_cols: Vec<proc_macro2::TokenStream> = if !fields.returning_cols.is_empty()
            {
                fields.returning_cols.clone()
            } else {
                // Non-Auto-PK: still need RETURNING something for the
                // audit helper's contract (it errors on empty
                // returning). Return the PK column so the audit row
                // can carry the assigned PK back. Some non-Auto PKs
                // are server-side-default (e.g. UUIDv4 default), so
                // RETURNING is genuinely useful.
                primary_key
                    .map(|(_, col)| {
                        let lit = col.as_str();
                        vec![quote!(#lit)]
                    })
                    .unwrap_or_default()
            };
            // A failed COMMIT rolls the row back: put the read-back values back too.
            let assigned: Vec<syn::Ident> = fields
                .auto_field_idents
                .iter()
                .map(|(ident, _, _)| ident.clone())
                .collect();
            let body = restore_auto_now_unless(
                &assigned,
                &quote!(::core::result::Result<(), #root::__rt::sql::ExecError>),
                &quote!(_saved.is_ok()),
                &quote! {
                    let mut _query = self.__rustango_insert_query();
                    // The audit row needs the PK even when Rust filled it.
                    if _query.returning.is_empty() {
                        _query.returning = ::std::vec![ #( #returning_cols ),* ];
                    }
                    #root::__rt::audit::insert_one_with_audit(pool, &_query, self, |_m: &Self, _op| {
                        _m.__rustango_audit_entry(_op)
                    })
                    .await
                },
            );
            quote! {
                /// Insert this row on any backend, with its audit row in the
                /// same transaction.
                ///
                /// Snapshot-style audit (post-write field values).
                ///
                /// # Errors
                /// As [`Self::insert`].
                pub async fn insert(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #body
                }
            }
        } else {
            quote!()
        }
    } else {
        // Keep the non-audited pool_insert_method we built earlier.
        pool_insert_method
    };

    // Update audited save_pool: now that insert_pool is wired for
    // audited Auto-PK models, save_pool can dispatch Auto::Unset →
    // insert_pool. Non-audited save_pool already does this.
    // v0.23.0-batch25 — diff-style audit on the audited save_pool path.
    // Replaces the snapshot-only emission with a per-backend transaction
    // body that:
    //  1. SELECTs the tracked columns by PK (typed Row::try_get per
    //     column), capturing BEFORE values
    //  2. compiles the UPDATE via pool.dialect() and runs it on the tx
    //  3. builds AFTER pairs from &self
    //  4. diffs BEFORE/AFTER, emits one PendingEntry with
    //     AuditOp::Update + diff_changes(...) on the same tx connection
    //  5. commits
    //
    // Per-backend arms inline the SQL string + placeholder shape, then
    // share the `audit_before_pair_tokens` decoder block (Row::try_get
    // is polymorphic over Row type — the same tokens work against
    // PgRow and MySqlRow as long as the field's Rust type implements
    // both Decode<Postgres> and Decode<MySql>, which Auto<T> +
    // primitives + chrono/uuid/serde_json::Value all do).
    let pool_save_method = if let Some(tracked) = audited_fields {
        if let Some((pk_ident, pk_col)) = primary_key {
            let pk_column_lit = pk_col.as_str();
            let partial = save_partial_methods(
                pk_ident,
                pk_column_lit,
                quote! {
                    self.__rustango_save_with_diff(
                        pool,
                        &_query,
                        ::core::option::Option::Some(&_wanted_cols),
                    )
                    .await
                },
            );
            // Per-tracked-column BEFORE-pair token list. Each entry
            // is `(col_lit, try_get_returning<value_ty>(row, col_lit) → Json)`.
            // The Row alias resolves to PgRow / MySqlRow per call site,
            // so the same template generates both the PG and MySQL bodies.
            let mk_before_pairs =
                |getter: &dyn Fn(&ColumnEntry) -> TokenStream2| -> Vec<TokenStream2> {
                    tracked
                        .iter()
                        .map(|c| {
                            let getter = getter(c);
                            let column_lit = c.column.as_str();
                            let value_ty = &c.value_ty;
                            quote! {
                                (
                                    #column_lit,
                                    match #getter::<#value_ty>(
                                        _audit_before_row, #column_lit,
                                    ) {
                                        ::core::result::Result::Ok(v) => {
                                            #root::__rt::core::__json_value(&v)
                                        }
                                        ::core::result::Result::Err(_) => #root::__rt::serde_json::Value::Null,
                                    },
                                )
                            }
                        })
                        .collect()
                };
            let before_pairs_pg = mk_before_pairs(&|_| quote!(#root::__rt::sql::try_get_returning));
            let before_pairs_my = mk_before_pairs(&|c| {
                if c.uuid_column {
                    quote!(#root::__rt::sql::try_get_flat_my)
                } else {
                    quote!(#root::__rt::sql::try_get_returning_my)
                }
            });
            let before_pairs_sqlite =
                mk_before_pairs(&|_| quote!(#root::__rt::sql::try_get_returning_sqlite));
            let tracked_cols: Vec<&str> = tracked.iter().map(|c| c.column.as_str()).collect();
            let pk_value_for_bind = if fields.pk_is_auto {
                quote!(self.#pk_ident.require()?)
            } else {
                quote!(::core::clone::Clone::clone(&self.#pk_ident))
            };
            let assignments = &fields.update_assignments;
            let unset_dispatch = if fields.pk_is_auto {
                quote! {
                    if matches!(self.#pk_ident, #root::__rt::sql::Auto::Unset) {
                        return self.insert(pool).await.map(|()| 1u64);
                    }
                }
            } else {
                quote!()
            };
            let write = restore_auto_now_unless(
                &fields.auto_now_idents,
                &save_ret,
                &save_keep,
                &quote! {
                    let _query = #root::__rt::core::UpdateQuery::new(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        ::std::vec![ #( #assignments ),* ],
                        #root::__rt::core::WhereExpr::Predicate(#root::__rt::core::Filter::new(
                            #pk_column_lit,
                            #root::__rt::core::Op::Eq,
                            ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                                ::core::clone::Clone::clone(&self.#pk_ident)
                            ),
                        )),
                    );
                    self.__rustango_save_with_diff(pool, &_query, ::core::option::Option::None)
                        .await
                        .and_then(#root::__rt::sql::__macro_internals::row_saved)
                },
            );
            let write_if_audited = restore_auto_now_unless(
                &fields.auto_now_idents,
                &save_ret,
                &save_keep,
                &quote! {
                    let _query = self.__rustango_save_if_query(column, #expected_value)?;
                    self.__rustango_save_with_diff(pool, &_query, ::core::option::Option::None)
                        .await
                },
            );
            quote! {
                /// Save this row on any backend, with a diff audit row
                /// (before and after) in the same transaction. An `Unset`
                /// `Auto` PK inserts instead; a PK with no row is `RowNotFound`.
                ///
                /// The audit row's `changes` JSON contains one
                /// `{ "field": { "before": …, "after": … } }` entry
                /// per tracked column whose value actually changed
                /// Keyed on the PK; global scopes do not apply.
                ///
                /// # Errors
                /// As [`Self::save`].
                pub async fn save(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    #unset_dispatch
                    #write
                }

                /// [`Self::save`], but only while `column` still holds
                /// `expected` — the value read with the row, such as
                /// `Post::updated_at`. `Ok(0)` when another write changed it
                /// first, or the row is gone: nothing is written or audited,
                /// and the caller reloads. A `NULL` `expected` matches `IS NULL`.
                ///
                /// # Errors
                /// `RowNotFound` for an `Unset` PK; otherwise as [`Self::save`].
                pub async fn save_if<C: #root::__rt::core::Column<Model = Self>>(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                    column: C,
                    expected: impl ::core::convert::Into<C::Value>,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    #write_if_audited
                }

                /// Run `query` and write its diff entry, limited to `only` columns.
                #[doc(hidden)]
                async fn __rustango_save_with_diff(
                    &self,
                    pool: &#root::__rt::sql::Pool,
                    query: &#root::__rt::core::UpdateQuery,
                    only: ::core::option::Option<&::std::collections::HashSet<&'static str>>,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    let mut _after_pairs = self.__rustango_audit_pairs();
                    if let ::core::option::Option::Some(only) = only {
                        _after_pairs.retain(|(col, _)| only.contains(col));
                    }
                    let _before_query = #root::__rt::audit::before_image_query(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        #pk_column_lit,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            #pk_value_for_bind,
                        ),
                        &[ #( #tracked_cols ),* ],
                    );
                    #root::__rt::audit::save_one_with_diff(
                        pool,
                        query,
                        &_before_query,
                        <Self as #root::__rt::core::Model>::SCHEMA.table,
                        self.__rustango_audit_pk(),
                        _after_pairs,
                        |_audit_before_row| ::std::vec![ #( #before_pairs_pg ),* ],
                        |_audit_before_row| ::std::vec![ #( #before_pairs_my ),* ],
                        |_audit_before_row| ::std::vec![ #( #before_pairs_sqlite ),* ],
                    ).await
                }

                #partial
            }
        } else {
            quote!()
        }
    } else {
        pool_save_method
    };

    // `delete_pool(&Pool)` — emitted for every model with a PK. Two
    // body shapes:
    // - non-audited: simple dispatch through `sql::delete_pool`
    // - audited: routes through `audit::delete_one_with_audit`,
    //   which opens a per-backend transaction wrapping DELETE +
    //   audit emit so the data write and audit row commit atomically.
    let pool_delete_method = {
        let pk_column_lit = primary_key.map(|(_, col)| col.as_str()).unwrap_or("id");
        let pk_ident_for_pool = primary_key.map(|(ident, _)| ident);
        if let Some(pk_ident) = pk_ident_for_pool {
            if audited_fields.is_some() {
                quote! {
                    /// Delete this row on any backend, with its audit row in
                    /// the same transaction.
                    /// Keyed on the PK; global scopes do not apply.
                    ///
                    /// # Errors
                    /// As [`Self::delete`].
                    pub async fn delete(
                        &self,
                        pool: &#root::__rt::sql::Pool,
                    ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                        let _query = #root::__rt::core::DeleteQuery::by_pk(
                            <Self as #root::__rt::core::Model>::SCHEMA,
                            #pk_column_lit,
                            ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                                ::core::clone::Clone::clone(&self.#pk_ident)
                            ),
                        );
                        let _audit_entry =
                            self.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete);
                        #root::__rt::audit::delete_one_with_audit(
                            pool, &_query, &_audit_entry,
                        ).await
                    }
                }
            } else {
                quote! {
                    /// Delete the row identified by this instance's primary key
                    /// against either backend. Equivalent to [`Self::delete`] but
                    /// takes [`#root::sql::Pool`] and dispatches per backend.
                    /// Global scopes do not apply.
                    ///
                    /// # Errors
                    /// As [`Self::delete`].
                    pub async fn delete(
                        &self,
                        pool: &#root::__rt::sql::Pool,
                    ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                        self.__rustango_delete_exec(pool).await
                    }
                }
            }
        } else {
            quote!()
        }
    };

    // Bulk writers on audited models write one audit row per affected
    // row, in the write's transaction (#1747).
    let (bulk_delete_run, destroy_run, bulk_update_run, truncate_run, truncate_cascade_run) =
        if audited_fields.is_some() {
            (
                quote!(#root::__rt::audit::delete_many_with_audit::<Self>(pool, &_query, |_r: &Self| {
                _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete)
            })
            .await),
                quote!(#root::__rt::audit::delete_each_with_audit::<Self>(pool, &_queries, |_r: &Self| {
                _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Delete)
            })
            .await),
                quote!(#root::__rt::audit::update_many_with_audit::<Self>(pool, &_query, |_r: &Self| {
                _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Update)
            })
            .await),
                quote!(#root::__rt::audit::truncate_with_audit(
                pool,
                <Self as #root::__rt::core::Model>::SCHEMA.table,
                #root::__rt::sql::TruncateMode::Plain,
            )
            .await),
                quote!(#root::__rt::audit::truncate_with_audit(
                pool,
                <Self as #root::__rt::core::Model>::SCHEMA.table,
                #root::__rt::sql::TruncateMode::Cascade,
            )
            .await
            .map(drop)),
            )
        } else {
            (
                quote!(#root::__rt::sql::delete_pool(pool, &_query).await),
                quote!(#root::__rt::sql::__rustango_delete_all_or_none(pool, _queries).await),
                quote!(#root::__rt::sql::update_pool(pool, &_query).await),
                quote!(#root::__rt::sql::truncate(pool, <Self as #root::__rt::core::Model>::SCHEMA).await),
                quote!(#root::__rt::sql::truncate_cascade(pool, <Self as #root::__rt::core::Model>::SCHEMA).await),
            )
        };

    // `refresh_from_db_pool(&mut self, pool)` — re-SELECT the row
    // matching this instance's PK and overwrite the in-memory state
    // with the freshly-fetched columns.
    // Issue #825. Only emitted when the model declares a PK; non-PK
    // models can't address a specific row.
    //
    // `replicate(&self)` — Eloquent-style clone-as-insertable. Copies
    // every field from `self`; resets the PK to `Auto::Unset` when
    // `pk_is_auto` so the next `save_pool` / `insert_pool` allocates
    // a fresh autoincrement value. Non-Auto PKs preserve the source
    // PK — the caller must overwrite before insert. Pure-Rust, no
    // I/O, no dialect surface.
    let refresh_replicate_methods = if let Some((pk_ident, _)) = primary_key {
        let other_field_clones: Vec<TokenStream2> = fields
            .column_entries
            .iter()
            .filter(|c| &c.ident != pk_ident)
            .map(|c| {
                let ident = &c.ident;
                quote! {
                    #ident: ::core::clone::Clone::clone(&self.#ident)
                }
            })
            .collect();
        let pk_clone_token = if fields.pk_is_auto {
            quote! { #pk_ident: #root::__rt::sql::Auto::Unset }
        } else {
            quote! { #pk_ident: ::core::clone::Clone::clone(&self.#pk_ident) }
        };
        let replicate_doc = if fields.pk_is_auto {
            quote! {
                /// Eloquent-style `replicate()` — return a clone of this
                /// row with the primary key reset to [`Auto::Unset`] so
                /// the copy is ready for `insert_pool` / `save_pool` to
                /// allocate a fresh autoincrement value. Every other
                /// field is `Clone`d verbatim. Issue #825.
                ///
                /// `auto_now_add` / `auto_now` timestamp fields are
                /// **not** reset (Eloquent's `replicate` doesn't reset
                /// them either) — pass them through the normal insert
                /// path if you want fresh values, or assign them
                /// explicitly after the call.
            }
        } else {
            quote! {
                /// Eloquent-style `replicate()` — clone this row
                /// verbatim. Because the primary key is **not** an
                /// `Auto<T>`, the clone keeps the source PK; the
                /// caller must overwrite `copy.<pk>` before inserting
                /// to avoid a unique-key violation. Issue #825.
            }
        };
        // 2026-06-07 — field-name / shortcut collision guard.
        //
        // The macro emits both `pub const <field>: <field>_col = ...`
        // (per-field typed-column const, used by the typed-builder
        // surface as `Post::id.eq(...)`) AND `pub async fn <shortcut>(...)`
        // for the Eloquent shortcuts (`count`, `sum`, `min` …). When a
        // model has a field named e.g. `count`, both items would land
        // in the same inherent impl with the same name, and the
        // compiler rejects the derive with "duplicate definitions".
        //
        // Drop the conflicting shortcut for that model. Callers can
        // still reach the same behavior via
        // `QuerySet::<Model>::default().count(&pool)`.
        let column_names: ::std::collections::HashSet<String> = fields
            .column_entries
            .iter()
            .map(|c| ident_name(&c.ident))
            .collect();
        let emit_if_no_field_collision = |name: &str, tokens: TokenStream2| -> TokenStream2 {
            if column_names.contains(name) {
                quote! {}
            } else {
                tokens
            }
        };
        let count_method = emit_if_no_field_collision(
            "count",
            quote! {
                /// Count rows of this model — `SELECT COUNT(*) FROM
                /// <table>`. Eloquent `Model::count()` parity.
                ///
                /// Skipped on models that already declare a field named
                /// `count`. Drop into `QuerySet::<Self>::default().count(&pool)`
                /// in that case.
                ///
                /// # Errors
                /// As [`CounterPool::count`].
                ///
                /// [`CounterPool::count`]: rustango::sql::CounterPool::count
                pub async fn count(
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<i64, #root::__rt::sql::ExecError> {
                    use #root::__rt::sql::CounterPool as _;
                    #root::__rt::query::QuerySet::<Self>::default()
                        .count(pool)
                        .await
                }
            },
        );
        let value_method = emit_if_no_field_collision(
            "value",
            quote! {
                /// Pluck a single scalar from the first row.
                /// Eloquent `Model::query()->value($col)` parity.
                ///
                /// Skipped on models that already declare a field named
                /// `value`. Drop into
                /// `QuerySet::<Self>::default().values_list_flat(col).first::<U>(&pool)` instead.
                ///
                /// # Errors
                /// As `ValuesFlatQuerySet::first`.
                pub async fn value<U>(
                    col: &str,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::core::option::Option<U>,
                    #root::__rt::sql::ExecError,
                >
                where
                    U: #root::__rt::sql::FlatScalar,
                {
                    let _col_static: &'static str = Self::__resolve_col(col)?;
                    #root::__rt::query::QuerySet::<Self>::default()
                        .values_list_flat(_col_static)
                        .first::<U>(pool)
                        .await
                }
            },
        );
        let sum_method = emit_if_no_field_collision(
            "sum",
            quote! {
                /// `SUM(col)` over every row. Eloquent `Model::sum($col)`.
                /// Skipped on models that already declare a field named
                /// `sum`.
                ///
                /// # Errors
                /// As [`#root::sql::fetch_aggregate_pool`].
                pub async fn sum<U>(
                    col: &str,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::core::option::Option<U>,
                    #root::__rt::sql::ExecError,
                >
                where
                    ::core::option::Option<U>: #root::__rt::sql::FlatScalar,
                {
                    #root::__rt::query::QuerySet::<Self>::default()
                        .sum::<U>(col, pool)
                        .await
                }
            },
        );
        let avg_method = emit_if_no_field_collision(
            "avg",
            quote! {
                /// `AVG(col)`. Eloquent `Model::avg($col)`. Skipped on
                /// models that already declare a field named `avg`.
                ///
                /// # Errors
                /// As [`#root::sql::fetch_aggregate_pool`].
                pub async fn avg<U>(
                    col: &str,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::core::option::Option<U>,
                    #root::__rt::sql::ExecError,
                >
                where
                    ::core::option::Option<U>: #root::__rt::sql::FlatScalar,
                {
                    #root::__rt::query::QuerySet::<Self>::default()
                        .avg::<U>(col, pool)
                        .await
                }
            },
        );
        let min_method = emit_if_no_field_collision(
            "min",
            quote! {
                /// `MIN(col)`. Eloquent `Model::min($col)`. Skipped on
                /// models that already declare a field named `min`.
                ///
                /// # Errors
                /// As [`#root::sql::fetch_aggregate_pool`].
                pub async fn min<U>(
                    col: &str,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::core::option::Option<U>,
                    #root::__rt::sql::ExecError,
                >
                where
                    ::core::option::Option<U>: #root::__rt::sql::FlatScalar,
                {
                    #root::__rt::query::QuerySet::<Self>::default()
                        .min::<U>(col, pool)
                        .await
                }
            },
        );
        let max_method = emit_if_no_field_collision(
            "max",
            quote! {
                /// `MAX(col)`. Eloquent `Model::max($col)`. Skipped on
                /// models that already declare a field named `max`.
                ///
                /// # Errors
                /// As [`#root::sql::fetch_aggregate_pool`].
                pub async fn max<U>(
                    col: &str,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::core::option::Option<U>,
                    #root::__rt::sql::ExecError,
                >
                where
                    ::core::option::Option<U>: #root::__rt::sql::FlatScalar,
                {
                    #root::__rt::query::QuerySet::<Self>::default()
                        .max::<U>(col, pool)
                        .await
                }
            },
        );
        let first_method = emit_if_no_field_collision(
            "first",
            quote! {
                /// First row of this model. Eloquent `Model::first()`.
                /// Skipped on models that already declare a field named
                /// `first`. Drop into `QuerySet::<Self>::default().first(&pool)`.
                ///
                /// # Errors
                /// As `QuerySet::first`.
                pub async fn first(
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::core::option::Option<Self>,
                    #root::__rt::sql::ExecError,
                > {
                    #root::__rt::query::QuerySet::<Self>::default()
                        .first(pool)
                        .await
                }
            },
        );
        let last_method = emit_if_no_field_collision(
            "last",
            quote! {
                /// Last row of this model by primary-key DESC.
                /// Eloquent `Model::query()->latest('id')->first()`
                /// parity — fetches the highest-PK row without
                /// requiring the caller to spell the PK column.
                /// Returns `None` on an empty table.
                ///
                /// Equivalent to `QuerySet::<Self>::default().last(&pool)`.
                /// Skipped on models that already declare a field
                /// named `last`.
                ///
                /// # Errors
                /// As `QuerySet::last`.
                pub async fn last(
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::core::option::Option<Self>,
                    #root::__rt::sql::ExecError,
                > {
                    #root::__rt::query::QuerySet::<Self>::default()
                        .last(pool)
                        .await
                }
            },
        );
        quote! {
            /// Re-SELECT this row by its primary key and overwrite
            /// every in-memory field with the freshly-fetched value.
            /// Issue #825.
            ///
            /// Use this when the row may have been modified by another
            /// process / connection / job since you read it — e.g. after
            /// a queued task callback, or to re-sync stale UI state
            /// before re-saving.
            ///
            /// Returns [`ExecError::Driver(sqlx::Error::RowNotFound)`]
            /// when the primary key no longer matches any row (e.g.
            /// the row was deleted concurrently).
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`]; also `RowNotFound` when
            /// the PK no longer exists.
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn refresh_from_db(
                &mut self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                match self.fresh(pool).await? {
                    ::core::option::Option::Some(_fresh) => {
                        *self = _fresh;
                        ::core::result::Result::Ok(())
                    }
                    ::core::option::Option::None => ::core::result::Result::Err(
                        #root::__rt::sql::ExecError::Driver(
                            #root::__rt::sql::sqlx::Error::RowNotFound,
                        ),
                    ),
                }
            }

            /// Atomically increment the integer column `col` by
            /// `by` for this row. Equivalent to
            /// `UPDATE <table> SET <col> = <col> + $1 WHERE <pk> = $2`.
            ///
            /// **Doesn't mutate `self`** — the in-memory copy is now
            /// stale; call [`Self::refresh_from_db`] /
            /// [`Self::fresh`] to re-sync. Returns the rows-
            /// affected count (0 when the PK doesn't match any row,
            /// 1 on success).
            ///
            /// `col` is the Rust field name as a string; unknown
            /// fields surface as `UnknownField` at runtime. Negative
            /// `by` values atomically decrement (see also
            /// [`Self::decrement`]).
            ///
            /// # Errors
            /// As [`UpdaterPool::execute_pool`].
            ///
            /// [`UpdaterPool::execute_pool`]: rustango::sql::UpdaterPool::execute_pool
            pub async fn increment(
                &self,
                col: &str,
                by: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                Self::__increment_one(self, col, by, pool).await
            }

            /// Sibling of [`Self::increment`] — atomically
            /// decrement this row's `col` by `by`. Eloquent
            /// `$model->decrement($col, $by)` parity. Equivalent to
            /// `self.increment(col, -by, &pool)`; the separate name
            /// keeps call sites readable.
            ///
            /// # Errors
            /// As [`Self::increment`].
            pub async fn decrement(
                &self,
                col: &str,
                by: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                Self::__increment_one(self, col, -by, pool).await
            }

            /// Bulk-increment: add `by` to `col` on every row of the
            /// table. Eloquent `Model::query()->increment($col, $by)`
            /// parity. Use for counters, score adjustments, view
            /// rollups.
            ///
            /// # Errors
            /// As [`UpdaterPool::execute_pool`].
            ///
            /// [`UpdaterPool::execute_pool`]: rustango::sql::UpdaterPool::execute_pool
            pub async fn increment_each(
                col: &str,
                by: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                Self::__increment_all(col, by, pool).await
            }

            /// Sibling of [`Self::increment_each`] — bulk-decrement.
            ///
            /// # Errors
            /// As [`Self::increment_each`].
            pub async fn decrement_each(
                col: &str,
                by: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                Self::__increment_all(col, -by, pool).await
            }

            /// Internal: forward to
            /// [`#root::sql::model_shortcuts::increment_one_pool`].
            /// One-line wrapper kept as a per-Model method so the
            /// macro's emitted `increment` / `decrement` instance
            /// calls don't have to thread `Self` through manually.
            #[doc(hidden)]
            pub async fn __increment_one(
                this: &Self,
                col: &str,
                by: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _pk_val: #root::__rt::core::SqlValue = ::core::convert::Into::into(
                    ::core::clone::Clone::clone(&this.#pk_ident),
                );
                #root::__rt::sql::model_shortcuts::increment_one_pool::<Self>(
                    ::core::stringify!(#pk_ident),
                    _pk_val,
                    col,
                    by,
                    pool,
                )
                .await
            }

            /// Internal: run
            /// [`#root::sql::model_shortcuts::increment_all_query`].
            #[doc(hidden)]
            pub async fn __increment_all(
                col: &str,
                by: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _query =
                    #root::__rt::sql::model_shortcuts::increment_all_query::<Self>(col, by)?;
                #bulk_update_run
            }

            /// Internal: forward to
            /// [`#root::sql::model_shortcuts::resolve_col`].
            #[doc(hidden)]
            pub fn __resolve_col(
                col: &str,
            ) -> ::core::result::Result<&'static str, #root::__rt::sql::ExecError> {
                #root::__rt::sql::model_shortcuts::resolve_col::<Self>(col)
            }

            /// Internal: forward to
            /// [`#root::sql::model_shortcuts::add_signed_expr`].
            #[doc(hidden)]
            #[must_use]
            pub fn __add_signed_expr(
                col_static: &'static str,
                signed_by: i64,
            ) -> #root::__rt::core::Expr {
                #root::__rt::sql::model_shortcuts::add_signed_expr(col_static, signed_by)
            }

            /// Re-SELECT this row by its primary key and return a
            /// **new** instance with the freshly-fetched fields.
            /// Eloquent `Model::fresh()` parity — non-mutating
            /// counterpart of [`Self::refresh_from_db`].
            ///
            /// Returns `Ok(None)` when the row was deleted
            /// concurrently — vs [`Self::refresh_from_db`]
            /// which surfaces that as `RowNotFound` because
            /// in-place mutation has nothing to write to.
            ///
            /// Useful when you want to compare the in-memory
            /// instance against the persisted state (audit-style
            /// diffs, conflict detection) without mutating the
            /// reference you already hold.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn fresh(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _pk_val: #root::__rt::core::SqlValue = ::core::convert::Into::into(
                    ::core::clone::Clone::clone(&self.#pk_ident),
                );
                // By key alone, as `save()` and `delete()` write it.
                let _rows: ::std::vec::Vec<Self> =
                    #root::__rt::query::QuerySet::<Self>::default()
                        .without_global_scopes()
                        .filter(::core::stringify!(#pk_ident), _pk_val)
                        .limit(1)
                        .fetch(pool)
                        .await?;
                ::core::result::Result::Ok(_rows.into_iter().next())
            }

            #replicate_doc
            #[must_use]
            pub fn replicate(&self) -> Self {
                Self {
                    #pk_clone_token,
                    #( #other_field_clones, )*
                }
            }

            #first_method

            #last_method

            /// Throwing counterpart of [`Self::first`] —
            /// errors with `RowNotFound` when the table is empty.
            /// Eloquent `Model::firstOrFail()` parity.
            ///
            /// # Errors
            /// As [`Self::first`]; additionally
            /// [`sqlx::Error::RowNotFound`] on empty tables.
            ///
            /// [`sqlx::Error::RowNotFound`]: rustango::sql::sqlx::Error::RowNotFound
            pub async fn first_or_fail(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError> {
                // Route through the queryset rather than `Self::first`,
                // which is suppressed on models with a field named
                // `first` (field/shortcut collision guard).
                match #root::__rt::query::QuerySet::<Self>::default().first(pool).await? {
                    ::core::option::Option::Some(_row) => ::core::result::Result::Ok(_row),
                    ::core::option::Option::None => ::core::result::Result::Err(
                        #root::__rt::sql::ExecError::Driver(
                            #root::__rt::sql::sqlx::Error::RowNotFound,
                        ),
                    ),
                }
            }

            /// Single-column projection — `SELECT <col> FROM
            /// <table>`. Returns `Vec<U>` where each element is the
            /// decoded value of the column. Eloquent
            /// `Model::pluck($column)` parity.
            ///
            /// Thin wrapper over `QuerySet::<Self>::default()
            /// .values_list_flat(col).fetch::<U>(pool)`. `U` is a
            /// `FlatScalar`; use `Option<_>` for a nullable column.
            ///
            /// # Errors
            /// As `ValuesFlatQuerySet::fetch`.
            pub async fn pluck<U>(
                col: &'static str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<::std::vec::Vec<U>, #root::__rt::sql::ExecError>
            where
                U: #root::__rt::sql::FlatScalar,
            {
                #root::__rt::query::QuerySet::<Self>::default()
                    .values_list_flat(col)
                    .fetch::<U>(pool)
                    .await
            }

            /// Eloquent `Model::chunk($n, fn ($chunk) { ... })` —
            /// stream every row of this model in batches of `n`,
            /// invoking the callback once per batch. Stable PK-ASC
            /// ordering so the LIMIT/OFFSET pagination is
            /// deterministic across drivers.
            ///
            /// The callback is async — it can do further DB work
            /// (writes, related-row lookups, queue dispatch) per
            /// batch. Return `Err(...)` from the callback to abort
            /// the iteration early; the error bubbles up.
            ///
            /// **When to use**: bulk processing flows that can't
            /// fit the whole table in memory — sending newsletters,
            /// running data migrations, computing summary
            /// statistics. For small / known-bounded tables, plain
            /// `Self::all(&pool)` is simpler.
            ///
            /// **Caveat**: ascending OFFSET pagination is O(N²) on
            /// large tables. For multi-million-row scans prefer
            /// keyset-by-PK (the standard "WHERE id > last_seen"
            /// shape) over `chunk(...)`.
            ///
            /// Skipped on models without a primary key — chunking
            /// needs a stable order to avoid skipping / repeating
            /// rows across batches.
            pub async fn chunk<F, Fut>(
                n: i64,
                pool: &#root::__rt::sql::Pool,
                mut cb: F,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError>
            where
                F: ::core::ops::FnMut(::std::vec::Vec<Self>) -> Fut,
                Fut: ::core::future::Future<
                    Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
                >,
            {
                use #root::__rt::sql::FetcherPool as _;
                // The field name: `filter` / `order_by` take fields, not columns.
                let pk_col = match <Self as #root::__rt::core::Model>::SCHEMA.primary_key() {
                    ::core::option::Option::Some(f) => f.name,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Ok(());
                    }
                };
                let mut offset: i64 = 0;
                loop {
                    let rows: ::std::vec::Vec<Self> =
                        #root::__rt::query::QuerySet::<Self>::default()
                            .order_by(&[(pk_col, false)])
                            .limit(n)
                            .offset(offset)
                            .fetch(pool)
                            .await?;
                    if rows.is_empty() {
                        return ::core::result::Result::Ok(());
                    }
                    let len = rows.len() as i64;
                    cb(rows).await?;
                    if len < n {
                        return ::core::result::Result::Ok(());
                    }
                    offset += n;
                }
            }

            /// Eloquent `Model::chunkById($n, fn (...))` — same
            /// per-batch callback shape as [`Self::chunk`], but uses
            /// **keyset pagination** (`WHERE pk > last_seen LIMIT n`)
            /// instead of OFFSET. O(N) total scan vs OFFSET's O(N²)
            /// — the right choice for multi-million-row sweeps.
            ///
            /// The keyset compares the primary key in its own type,
            /// so any orderable PK works (`i32`, `i64`, UUID, string).
            ///
            /// Callback errors abort iteration; the error bubbles up
            /// unchanged. Empty table → callback invoked zero times.
            pub async fn chunk_by_id<F, Fut>(
                n: i64,
                pool: &#root::__rt::sql::Pool,
                mut cb: F,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError>
            where
                F: ::core::ops::FnMut(::std::vec::Vec<Self>) -> Fut,
                Fut: ::core::future::Future<
                    Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
                >,
            {
                use #root::__rt::sql::FetcherPool as _;
                // The field name: `filter` / `order_by` take fields, not columns.
                let pk_col = match <Self as #root::__rt::core::Model>::SCHEMA.primary_key() {
                    ::core::option::Option::Some(f) => f.name,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Ok(());
                    }
                };
                // The largest PK seen, in the PK's own type; none before
                // the first batch.
                let key = ::std::format!("{}__gt", pk_col);
                let mut last_seen: ::core::option::Option<#root::__rt::core::SqlValue> =
                    ::core::option::Option::None;
                loop {
                    let mut qs = #root::__rt::query::QuerySet::<Self>::default();
                    if let ::core::option::Option::Some(v) = last_seen.take() {
                        qs = qs.filter(key.as_str(), v);
                    }
                    let rows: ::std::vec::Vec<Self> = qs
                        .order_by(&[(pk_col, false)])
                        .limit(n)
                        .fetch(pool)
                        .await?;
                    let len = rows.len() as i64;
                    // Capture the last row's PK BEFORE moving rows
                    // into the callback.
                    let ::core::option::Option::Some(max_pk) =
                        rows.last().map(|r| r.__rustango_pk_value())
                    else {
                        return ::core::result::Result::Ok(());
                    };
                    cb(rows).await?;
                    if len < n {
                        return ::core::result::Result::Ok(());
                    }
                    last_seen = ::core::option::Option::Some(max_pk);
                }
            }

            /// Eloquent `Model::each(fn ($row) { ... }, $n)` —
            /// per-row callback companion to [`Self::chunk`].
            /// Streams every row in keyset-paginated batches of
            /// `batch` size, calling `cb` once per row.
            ///
            /// Inherits the keyset-paginated scan of
            /// [`Self::chunk_by_id`] (O(N) total).
            ///
            /// ```ignore
            /// Post::each(500, &pool, |p| async move {
            ///     reindex(p).await?;
            ///     Ok(())
            /// }).await?;
            /// ```
            ///
            /// Return `Err(...)` from the callback to abort
            /// iteration; the error bubbles up unchanged.
            pub async fn each<F, Fut>(
                batch: i64,
                pool: &#root::__rt::sql::Pool,
                mut cb: F,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError>
            where
                F: ::core::ops::FnMut(Self) -> Fut,
                Fut: ::core::future::Future<
                    Output = ::core::result::Result<(), #root::__rt::sql::ExecError>,
                >,
            {
                use #root::__rt::sql::FetcherPool as _;
                // The field name: `filter` / `order_by` take fields, not columns.
                let pk_col = match <Self as #root::__rt::core::Model>::SCHEMA.primary_key() {
                    ::core::option::Option::Some(f) => f.name,
                    ::core::option::Option::None => {
                        return ::core::result::Result::Ok(());
                    }
                };
                let key = ::std::format!("{}__gt", pk_col);
                let mut last_seen: ::core::option::Option<#root::__rt::core::SqlValue> =
                    ::core::option::Option::None;
                loop {
                    let mut qs = #root::__rt::query::QuerySet::<Self>::default();
                    if let ::core::option::Option::Some(v) = last_seen.take() {
                        qs = qs.filter(key.as_str(), v);
                    }
                    let rows: ::std::vec::Vec<Self> = qs
                        .order_by(&[(pk_col, false)])
                        .limit(batch)
                        .fetch(pool)
                        .await?;
                    let len = rows.len() as i64;
                    let ::core::option::Option::Some(max_pk) =
                        rows.last().map(|r| r.__rustango_pk_value())
                    else {
                        return ::core::result::Result::Ok(());
                    };
                    for row in rows {
                        cb(row).await?;
                    }
                    if len < batch {
                        return ::core::result::Result::Ok(());
                    }
                    last_seen = ::core::option::Option::Some(max_pk);
                }
            }

            /// Delete every row of this model with one `DELETE FROM
            /// <table>` on every backend; returns the rows deleted. Each
            /// FK's `ON DELETE` applies, so a `RESTRICT` / `NO ACTION`
            /// row still pointing here refuses it; see
            /// [`truncate_cascade`](Self::truncate_cascade).
            ///
            /// **Use only in tests / fixture-reset flows.** No per-row
            /// `pre_delete` / `post_delete` signals fire. An audited model
            /// gets one bulk audit entry, not one per row. Global scopes
            /// do not apply: every row goes, generic M2M links too.
            ///
            /// # Errors
            /// As [`truncate`].
            ///
            /// [`truncate`]: rustango::sql::truncate
            pub async fn truncate(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #truncate_run
            }

            /// [`truncate`](Self::truncate), also emptying every table
            /// that references this one, transitively and whatever its
            /// `ON DELETE`. The same on every backend.
            ///
            /// # Errors
            /// As [`truncate_cascade`].
            ///
            /// [`truncate_cascade`]: rustango::sql::truncate_cascade
            pub async fn truncate_cascade(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #truncate_cascade_run
            }

            /// Bulk-delete every row whose primary key is in
            /// `pks` — `DELETE FROM <table> WHERE <pk> IN (...)`.
            /// Returns the affected row count.
            ///
            /// Eloquent `Model::destroy([1, 2, 3])` parity.
            /// Empty `pks` is a no-op (returns 0). All or none: past
            /// the bind cap the batches share one transaction.
            ///
            /// Accepts any iterable whose elements are
            /// `Into<SqlValue>` — `Vec<i64>`, `&[i64]`,
            /// `[i64; N]`, etc.
            ///
            /// # Errors
            /// As `delete_pool`.
            pub async fn destroy<V>(
                pks: impl ::core::iter::IntoIterator<Item = V>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError>
            where
                V: ::core::convert::Into<#root::__rt::core::SqlValue>,
            {
                let _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                    pks.into_iter().map(::core::convert::Into::into).collect();
                if _values.is_empty() {
                    return ::core::result::Result::Ok(0);
                }
                let _pk = <Self as #root::__rt::core::Model>::SCHEMA
                    .primary_key()
                    .ok_or_else(|| {
                        #root::__rt::sql::ExecError::Sql(#root::__rt::sql::SqlError::MissingPrimaryKey)
                    })?;
                // One statement per `IN` list the dialect can bind, all or none.
                let mut _queries = ::std::vec::Vec::new();
                for _keys in #root::__rt::sql::__rustango_in_batches::<Self>(pool, _values)? {
                    _queries.push(
                        #root::__rt::query::QuerySet::<Self>::default()
                            .filter_op(
                                _pk.name,
                                #root::__rt::core::Op::In,
                                #root::__rt::core::SqlValue::List(_keys),
                            )
                            .compile_delete()?,
                    );
                }
                #destroy_run
            }

            /// Fetch every row where `<col> = <val>`. Eloquent
            /// `Model::where($col, $val)->get()` parity.
            ///
            /// Thin wrapper over `QuerySet::<Self>::default()
            /// .filter(col, val).fetch(pool)`. For one row,
            /// use [`Self::first_where`]; for a chain that
            /// needs further `.filter()` / `.order_by()` /
            /// `.limit()`, drop down to `Self::query().filter(...)`
            /// directly.
            ///
            /// `val` accepts any value `Into<SqlValue>` so plain
            /// strings, ints, UUIDs, etc. all work.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_(
                col: &str,
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(col, val)
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> IN (vals)`. Eloquent
            /// `Model::whereIn($col, $vals)->get()` parity. Empty
            /// `vals` returns no rows (matches SQL's empty-IN
            /// semantics).
            ///
            /// `vals` accepts any iterable whose items are
            /// `Into<SqlValue>` — `Vec<i64>`, `&[&str]`, `[Uuid; N]`,
            /// etc.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_in<V>(
                col: &str,
                vals: impl ::core::iter::IntoIterator<Item = V>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            >
            where
                V: ::core::convert::Into<#root::__rt::core::SqlValue>,
            {
                use #root::__rt::sql::FetcherPool as _;
                let _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                    vals.into_iter().map(::core::convert::Into::into).collect();
                if _values.is_empty() {
                    return ::core::result::Result::Ok(::std::vec::Vec::new());
                }
                let _key = ::std::format!("{}__in", col);
                let _batches = #root::__rt::sql::__rustango_in_batches::<Self>(pool, _values)?;
                let _split = _batches.len() > 1;
                let mut _rows = ::std::vec::Vec::new();
                for _keys in _batches {
                    _rows.extend(
                        #root::__rt::query::QuerySet::<Self>::default()
                            .filter(&_key, #root::__rt::core::SqlValue::List(_keys))
                            .fetch(pool)
                            .await?,
                    );
                }
                if _split {
                    _rows = #root::__rt::sql::__rustango_dedupe_by_pk(_rows);
                }
                ::core::result::Result::Ok(_rows)
            }

            /// Fetch every row where `<col> NOT IN (vals)`. Eloquent
            /// `Model::whereNotIn($col, $vals)->get()` parity. Empty
            /// `vals` returns every row (matches SQL's empty-NOT-IN
            /// semantics — vacuously true for every row).
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`]; `ExecError::InListUnsplittable`
            /// when `vals` pass the backend's bind cap.
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_not_in<V>(
                col: &str,
                vals: impl ::core::iter::IntoIterator<Item = V>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            >
            where
                V: ::core::convert::Into<#root::__rt::core::SqlValue>,
            {
                use #root::__rt::sql::FetcherPool as _;
                let _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                    vals.into_iter().map(::core::convert::Into::into).collect();
                if _values.is_empty() {
                    return #root::__rt::query::QuerySet::<Self>::default()
                        .fetch(pool)
                        .await;
                }
                let _key = ::std::format!("{}__not_in", col);
                // A `NOT IN` cannot be split: past the bind cap it is refused.
                let _values = #root::__rt::sql::__rustango_one_in_list::<Self>(pool, _values)?;
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, #root::__rt::core::SqlValue::List(_values))
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> IS NULL`. Eloquent
            /// `Model::whereNull($col)->get()` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_null(
                col: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__isnull", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, #root::__rt::core::SqlValue::Bool(true))
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> IS NOT NULL`. Eloquent
            /// `Model::whereNotNull($col)->get()` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_not_null(
                col: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__isnull", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, #root::__rt::core::SqlValue::Bool(false))
                    .fetch(pool)
                    .await
            }

            /// Fetch up to `n` rows in random order. Eloquent
            /// `Model::inRandomOrder()->limit($n)->get()` /
            /// `Model::query()->inRandomOrder()->get()->take($n)`
            /// parity. **Performance caveat**: random ordering
            /// forces a full table scan + per-row random key sort;
            /// the optimizer cannot use an index. Prefer a
            /// `pk >= rand_offset LIMIT N` walk for huge tables.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn random_n(
                n: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .order_random()
                    .limit(n)
                    .fetch(pool)
                    .await
            }

            /// Fetch one row in random order. Eloquent
            /// `Model::inRandomOrder()->first()` parity. Same
            /// performance caveat as [`Self::random_n`].
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn random(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<Self>,
                #root::__rt::sql::ExecError,
            > {
                ::core::result::Result::Ok(
                    Self::random_n(1, pool).await?.into_iter().next(),
                )
            }

            /// Fetch every row ordered ASC by `field`. Eloquent
            /// `Model::oldest($field)->get()` parity — the multi-row
            /// counterpart of [`Self::earliest`].
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn oldest(
                field: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .order_by(&[(field, false)])
                    .fetch(pool)
                    .await
            }

            /// Fetch every row ordered DESC by `field`. Eloquent
            /// `Model::latest($field)->get()` parity — the multi-row
            /// counterpart of [`Self::latest`].
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn newest(
                field: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .order_by(&[(field, true)])
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `EXTRACT(YEAR FROM <col>) = year`.
            /// Eloquent `Model::whereYear($col, $year)->get()` parity.
            /// Routes through the existing `__year` lookup suffix
            /// (issue #829).
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_year(
                col: &str,
                year: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__year", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, #root::__rt::core::SqlValue::I64(year))
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `EXTRACT(MONTH FROM <col>) = month`.
            /// Eloquent `Model::whereMonth($col, $m)->get()` parity.
            /// `month` is 1–12.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_month(
                col: &str,
                month: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__month", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, #root::__rt::core::SqlValue::I64(month))
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `EXTRACT(DAY FROM <col>) = day`.
            /// Eloquent `Model::whereDay($col, $d)->get()` parity.
            /// `day` is 1–31.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_day(
                col: &str,
                day: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__day", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, #root::__rt::core::SqlValue::I64(day))
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `EXTRACT(HOUR FROM <col>) = hour`.
            /// Eloquent `Model::whereHour($col, $h)->get()` parity.
            /// `hour` is 0–23.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_hour(
                col: &str,
                hour: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__hour", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, #root::__rt::core::SqlValue::I64(hour))
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `EXTRACT(MINUTE FROM <col>) = minute`.
            /// Eloquent `Model::whereMinute($col, $m)->get()` parity.
            /// `minute` is 0–59.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_minute(
                col: &str,
                minute: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__minute", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, #root::__rt::core::SqlValue::I64(minute))
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> LIKE <pattern>` —
            /// caller-supplied pattern (must include `%` / `_`
            /// wildcards manually). Eloquent `Model::whereLike`
            /// parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_like(
                col: &str,
                pattern: impl ::core::convert::Into<::std::string::String>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__like", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(
                        &_key,
                        #root::__rt::core::SqlValue::String(pattern.into()),
                    )
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> ILIKE <pattern>` —
            /// case-insensitive LIKE (PG native, MySQL/SQLite
            /// emulated via `LOWER(col) LIKE LOWER(pattern)`).
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_ilike(
                col: &str,
                pattern: impl ::core::convert::Into<::std::string::String>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__ilike", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(
                        &_key,
                        #root::__rt::core::SqlValue::String(pattern.into()),
                    )
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col>` starts with `prefix`
            /// (auto-appends `%`). Eloquent
            /// `whereLike("col", "$prefix%")` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_starts_with(
                col: &str,
                prefix: impl ::core::convert::Into<::std::string::String>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__startswith", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(
                        &_key,
                        #root::__rt::core::SqlValue::String(prefix.into()),
                    )
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col>` ends with `suffix`
            /// (auto-prepends `%`). Eloquent
            /// `whereLike("col", "%$suffix")` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_ends_with(
                col: &str,
                suffix: impl ::core::convert::Into<::std::string::String>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__endswith", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(
                        &_key,
                        #root::__rt::core::SqlValue::String(suffix.into()),
                    )
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col>` contains `substr`
            /// (auto-wraps with `%`).
            /// Eloquent `whereLike("col", "%$substr%")` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_contains(
                col: &str,
                substr: impl ::core::convert::Into<::std::string::String>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__contains", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(
                        &_key,
                        #root::__rt::core::SqlValue::String(substr.into()),
                    )
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> > val`. Eloquent
            /// `Model::where($col, ">", $val)->get()` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_gt(
                col: &str,
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__gt", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, val)
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> >= val`. Eloquent
            /// `Model::where($col, ">=", $val)->get()` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_gte(
                col: &str,
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__gte", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, val)
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> < val`. Eloquent
            /// `Model::where($col, "<", $val)->get()` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_lt(
                col: &str,
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__lt", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, val)
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> <= val`. Eloquent
            /// `Model::where($col, "<=", $val)->get()` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_lte(
                col: &str,
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__lte", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, val)
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> <> val`. Eloquent
            /// `Model::where($col, "!=", $val)->get()` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_ne(
                col: &str,
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__ne", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, val)
                    .fetch(pool)
                    .await
            }

            /// Fetch every row matching `<col> = val` for ANY of the
            /// listed columns. Eloquent `Model::whereAny($cols, $val)`
            /// parity. Empty `cols` returns no rows.
            ///
            /// Resolves each `&str` column to its SCHEMA-registered
            /// `&'static str` once and builds a single OR-composed
            /// `Q` expression (`col1 = ? OR col2 = ? OR …`).
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`]; `QueryError::UnknownField`
            /// when any column is not declared on the model.
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_any(
                cols: &[&str],
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                Self::__where_multi(cols, val, false, pool).await
            }

            /// Fetch every row matching `<col> = val` for ALL listed
            /// columns. Eloquent `Model::whereAll($cols, $val)` parity.
            /// Empty `cols` returns every row (vacuous AND).
            ///
            /// # Errors
            /// As [`Self::where_any`].
            pub async fn where_all(
                cols: &[&str],
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                Self::__where_multi(cols, val, true, pool).await
            }

            /// Internal: build a Q expression composing `cols` via
            /// AND (`all`) or OR (`!all`), then fetch. Backs
            /// `where_any` / `where_all`.
            #[doc(hidden)]
            pub async fn __where_multi(
                cols: &[&str],
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                all: bool,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                #root::__rt::sql::model_shortcuts::where_multi_pool::<Self>(cols, val, all, pool)
                    .await
            }

            /// Fetch up to `n` rows. Eloquent `Model::take($n)->get()`
            /// parity. PK-ordered
            /// is NOT guaranteed without an explicit `order_by` —
            /// drop into `Self::query()` for that.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn take(
                n: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .limit(n)
                    .fetch(pool)
                    .await
            }

            /// Fetch the page-th window of `per_page` rows
            /// (1-indexed). Eloquent
            /// `Model::query()->forPage($page, $perPage)->get()`
            /// parity. The DB scans an `OFFSET (page - 1) * per_page
            /// LIMIT per_page`; for large offsets this is O(N) —
            /// prefer keyset pagination via PK on hot paths.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn for_page(
                page: i64,
                per_page: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _offset = #root::__rt::list_params::page_offset(page, per_page);
                #root::__rt::query::QuerySet::<Self>::default()
                    .limit(per_page)
                    .offset(_offset)
                    .fetch(pool)
                    .await
            }

            /// Eloquent `Model::paginate($per_page, $page)` — fetch
            /// one page of rows AND the total row count in one
            /// call. Returns `(rows, total)`. Two queries: a
            /// LIMIT/OFFSET SELECT for the page + a `SELECT COUNT(*)`
            /// for the total.
            ///
            /// Useful for paginated UIs that need both the visible
            /// rows AND a "Page X of Y" / total-count widget. For
            /// large tables prefer keyset pagination + cached count;
            /// every call to `paginate` re-counts the full table.
            ///
            /// Same 1-indexed `page` convention as [`Self::for_page`].
            ///
            /// # Errors
            /// As [`Self::for_page`] and [`Self::count`].
            pub async fn paginate(
                page: i64,
                per_page: i64,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                (::std::vec::Vec<Self>, i64),
                #root::__rt::sql::ExecError,
            > {
                // Route through the queryset rather than `Self::count`:
                // the `count` inherent method is suppressed on models
                // that declare a field named `count` (field/shortcut
                // collision guard), and `paginate` must still compile
                // for those models.
                let total = {
                    use #root::__rt::sql::CounterPool as _;
                    #root::__rt::query::QuerySet::<Self>::default()
                        .count(pool)
                        .await?
                };
                let rows = Self::for_page(page, per_page, pool).await?;
                ::core::result::Result::Ok((rows, total))
            }

            /// Bulk-update — set `set_col = set_val` on every row
            /// matching `where_col = where_val`. Returns affected row
            /// count. Eloquent
            /// `Model::where($where_col, $where_val)->update([$set_col => $set_val])`
            /// parity.
            ///
            /// For multi-column updates drop into the queryset
            /// builder: `Self::query().filter(...).update().set(...).set(...).execute_pool(&pool)`.
            ///
            /// # Errors
            /// As [`UpdaterPool::execute_pool`].
            ///
            /// [`UpdaterPool::execute_pool`]: rustango::sql::UpdaterPool::execute_pool
            pub async fn update_where(
                where_col: &str,
                where_val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                set_col: &str,
                set_val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _query = #root::__rt::query::QuerySet::<Self>::default()
                    .filter(where_col, where_val)
                    .update()
                    .set(set_col, set_val)
                    .compile()?;
                #bulk_update_run
            }

            /// Bulk-delete — remove every row matching
            /// `where_col = where_val`. Returns affected row count.
            /// Eloquent
            /// `Model::where($where_col, $where_val)->delete()` parity.
            ///
            /// # Errors
            /// As [`#root::sql::delete_pool`].
            pub async fn delete_where(
                where_col: &str,
                where_val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _query = #root::__rt::query::QuerySet::<Self>::default()
                    .filter_op(where_col, #root::__rt::core::Op::Eq, where_val)
                    .compile_delete()?;
                #bulk_delete_run
            }

            /// Bulk-update — set `set_col = set_val` on EVERY row of
            /// this model's table. **No WHERE clause** — use with
            /// care. Eloquent `Model::query()->update([$col => $val])`
            /// parity.
            ///
            /// Use for backfills, one-shot reset flows, etc. The
            /// returned count is rows affected.
            ///
            /// # Errors
            /// As [`UpdaterPool::execute_pool`].
            ///
            /// [`UpdaterPool::execute_pool`]: rustango::sql::UpdaterPool::execute_pool
            pub async fn update_all(
                set_col: &str,
                set_val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _query = #root::__rt::query::QuerySet::<Self>::default()
                    .update()
                    .set(set_col, set_val)
                    .compile()?;
                #bulk_update_run
            }

            /// Fetch every row where `<col> NOT LIKE <pattern>`.
            /// Eloquent `Model::whereNotLike` parity. Pattern is
            /// passed verbatim — caller controls `%` / `_`.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_not_like(
                col: &str,
                pattern: impl ::core::convert::Into<::std::string::String>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__not_like", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(
                        &_key,
                        #root::__rt::core::SqlValue::String(pattern.into()),
                    )
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> NOT ILIKE <pattern>` —
            /// case-insensitive `NOT LIKE` (PG native, MySQL /
            /// SQLite emulated via `LOWER(col) NOT LIKE LOWER(pattern)`).
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_not_ilike(
                col: &str,
                pattern: impl ::core::convert::Into<::std::string::String>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__not_ilike", col);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(
                        &_key,
                        #root::__rt::core::SqlValue::String(pattern.into()),
                    )
                    .fetch(pool)
                    .await
            }

            /// Fetch every row where `<col> NOT BETWEEN lo AND hi`.
            /// Eloquent `Model::whereNotBetween($col, [$lo, $hi])`
            /// parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_not_between(
                col: &str,
                lo: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                hi: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__not_between", col);
                let _vals = #root::__rt::core::SqlValue::List(::std::vec![
                    ::core::convert::Into::into(lo),
                    ::core::convert::Into::into(hi),
                ]);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, _vals)
                    .fetch(pool)
                    .await
            }

            /// Returns the SQL table name for this model. Eloquent
            /// `$model->getTable()` parity.
            #[must_use]
            pub fn table_name() -> &'static str {
                <Self as #root::__rt::core::Model>::SCHEMA.table
            }

            /// Returns the SQL column name of this model's primary
            /// key, or `None` when the model has no
            /// `#[rustango(primary_key)]`. Eloquent
            /// `$model->getKeyName()` parity.
            #[must_use]
            pub fn primary_key_column() -> ::core::option::Option<&'static str> {
                <Self as #root::__rt::core::Model>::SCHEMA
                    .primary_key()
                    .map(|f| f.column)
            }

            /// Fetch every row where `<col> BETWEEN lo AND hi`
            /// (inclusive on both ends — same as SQL). Eloquent
            /// `Model::whereBetween($col, [$lo, $hi])->get()` parity.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn where_between(
                col: &str,
                lo: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                hi: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                let _key = ::std::format!("{}__between", col);
                let _vals = #root::__rt::core::SqlValue::List(::std::vec![
                    ::core::convert::Into::into(lo),
                    ::core::convert::Into::into(hi),
                ]);
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(&_key, _vals)
                    .fetch(pool)
                    .await
            }

            /// Fetch the first row where `<col> = <val>`. Returns
            /// `Ok(None)` when no row matches. Eloquent
            /// `Model::firstWhere($col, $val)` parity.
            ///
            /// Thin wrapper over `QuerySet::<Self>::default()
            /// .filter(col, val).first(pool)`. Use this when you
            /// want one row identified by a non-PK column (e.g.
            /// `User::first_where_pool("email", "x@y.com", &pool)`).
            ///
            /// `val` accepts any value `Into<SqlValue>` so plain
            /// strings, ints, UUIDs, etc. all work.
            ///
            /// # Errors
            /// As `QuerySet::first`.
            pub async fn first_where(
                col: &str,
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<Self>,
                #root::__rt::sql::ExecError,
            > {
                #root::__rt::query::QuerySet::<Self>::default()
                    .filter(col, val)
                    .first(pool)
                    .await
            }

            #value_method

            /// Fetch the row with the largest non-NULL `field` value.
            /// Returns `Ok(None)` when the table is empty or every
            /// `field` is NULL. Thin wrapper over
            /// `QuerySet::<Self>::default().latest(field, pool)`.
            ///
            /// **Field name** is the Rust field ident as a string
            /// (not the SQL column). It is a runtime `&str`, so an
            /// unknown one compiles and surfaces as
            /// `ExecError::Query(QueryError::UnknownField)` when the
            /// query runs.
            ///
            /// # Errors
            /// As `QuerySet::latest`.
            pub async fn latest(
                field: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<Self>,
                #root::__rt::sql::ExecError,
            > {
                #root::__rt::query::QuerySet::<Self>::default()
                    .latest(field, pool)
                    .await
            }

            /// Sibling of [`Self::latest`]: fetches the row with the
            /// smallest non-NULL `field` value.
            ///
            /// # Errors
            /// As [`Self::latest`].
            pub async fn earliest(
                field: &str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<Self>,
                #root::__rt::sql::ExecError,
            > {
                #root::__rt::query::QuerySet::<Self>::default()
                    .earliest(field, pool)
                    .await
            }

            #count_method

            /// `true` when the table contains at least one row.
            /// Eloquent `Model::query()->exists()` parity. Thin wrapper
            /// over `QuerySet::<Self>::default().exists(pool)`.
            ///
            /// # Errors
            /// As [`ExistsPool::exists`].
            ///
            /// [`ExistsPool::exists`]: rustango::sql::ExistsPool::exists
            pub async fn exists(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                use #root::__rt::sql::ExistsPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .exists(pool)
                    .await
            }

            /// Inverse of [`Self::exists`] — returns `true` when
            /// the table has zero rows. Eloquent
            /// `Model::doesntExist()` parity.
            ///
            /// # Errors
            /// As [`Self::exists`].
            pub async fn doesnt_exist(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                Self::exists(pool).await.map(|e| !e)
            }

            /// Eloquent `Model::query()->whereKey($pk)->exists()` —
            /// `true` when a row with primary key `pk` exists in
            /// the table. Sugar over
            /// `QuerySet::<Self>::default().contains_pk(pool, pk)`.
            ///
            /// Differs from [`Self::exists`] (which checks "any row
            /// in the table") by checking a specific PK existence.
            /// Cheaper than `Self::find(pk, &pool).await?.is_some()`
            /// because the row is never materialized — the SQL is
            /// `SELECT COUNT(*) > 0 FROM <table> WHERE pk = ?`.
            ///
            /// # Errors
            /// As [`#root::sql::ExistsPool::contains_pk`].
            pub async fn contains_pk(
                pk: impl ::core::convert::Into<#root::__rt::core::SqlValue> + ::core::marker::Send,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<bool, #root::__rt::sql::ExecError> {
                use #root::__rt::sql::ExistsPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .contains_pk(pool, pk)
                    .await
            }

            #sum_method
            #avg_method
            #min_method
            #max_method

            /// Fetch every row of this model from `pool`. Eloquent
            /// `Model::all()` parity — a thin wrapper over
            /// `QuerySet::<Self>::default().fetch(pool)`.
            ///
            /// **Use with care on large tables** — there's no
            /// pagination or limit; the entire table is materialized
            /// into memory. For anything beyond fixture / lookup
            /// tables, page through `QuerySet::<Self>::default()
            /// .order_by(...).limit(N).offset(M).fetch(pool)`
            /// or stream via `.iterator(chunk_size)`.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn all(
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<::std::vec::Vec<Self>, #root::__rt::sql::ExecError>
            {
                use #root::__rt::sql::FetcherPool as _;
                #root::__rt::query::QuerySet::<Self>::default()
                    .fetch(pool)
                    .await
            }

            /// Look up every row whose primary key is in `pks`.
            /// Returns the matching rows in **inventory** order — NOT
            /// the order of `pks`. Empty `pks` returns an empty
            /// `Vec`. Eloquent `Model::find([1, 2, 3])` (when called
            /// with a list) parity.
            ///
            /// Thin wrapper over `QuerySet::<Self>::default()
            /// .filter("<pk>__in", SqlValue::List([...])).fetch(pool)`.
            /// Caller-supplied PKs that don't match a row are
            /// silently skipped (the returned vec is shorter than
            /// the input list). For an order-preserving / "fail
            /// when any missing" variant, build the queryset
            /// explicitly with `in_bulk` instead.
            ///
            /// Accepts any iterable whose elements are
            /// `Into<SqlValue>` — `Vec<i64>`, `&[i64]`, `[i64; N]`,
            /// `Vec<Uuid>`, etc.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn find_many<V>(
                pks: impl ::core::iter::IntoIterator<Item = V>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            >
            where
                V: ::core::convert::Into<#root::__rt::core::SqlValue>,
            {
                use #root::__rt::sql::FetcherPool as _;
                let _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                    pks.into_iter().map(::core::convert::Into::into).collect();
                if _values.is_empty() {
                    return ::core::result::Result::Ok(::std::vec::Vec::new());
                }
                let _key = ::std::format!("{}__in", ::core::stringify!(#pk_ident));
                let _batches = #root::__rt::sql::__rustango_in_batches::<Self>(pool, _values)?;
                let _split = _batches.len() > 1;
                let mut _rows = ::std::vec::Vec::new();
                for _keys in _batches {
                    _rows.extend(
                        #root::__rt::query::QuerySet::<Self>::default()
                            .filter(&_key, #root::__rt::core::SqlValue::List(_keys))
                            .fetch(pool)
                            .await?,
                    );
                }
                if _split {
                    _rows = #root::__rt::sql::__rustango_dedupe_by_pk(_rows);
                }
                ::core::result::Result::Ok(_rows)
            }

            /// Look up the row whose primary key equals `pk`. Returns
            /// `Ok(None)` when no row matches, rather than erroring.
            /// Eloquent `Model::find`
            /// shape — accepts any value `Into<SqlValue>`.
            ///
            /// One-liner shortcut for the common
            /// `QuerySet::<Self>::default().filter("<pk_field>", pk)
            /// .limit(1).fetch(pool).await?.into_iter().next()`
            /// dance.
            ///
            /// # Errors
            /// As [`FetcherPool::fetch`].
            ///
            /// [`FetcherPool::fetch`]: rustango::sql::FetcherPool::fetch
            pub async fn find(
                pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<::core::option::Option<Self>, #root::__rt::sql::ExecError>
            {
                use #root::__rt::sql::FetcherPool as _;
                // `where_key` fits an integer to the key's width.
                let mut _rows: ::std::vec::Vec<Self> =
                    #root::__rt::query::QuerySet::<Self>::default()
                        .where_key(pk)
                        .limit(1)
                        .fetch(pool)
                        .await?;
                ::core::result::Result::Ok(_rows.into_iter().next())
            }

            /// Look up the row whose primary key equals `pk`. Errors
            /// when no row matches — the throwing counterpart of
            /// [`Self::find`]. Eloquent `Model::findOrFail`
            /// parity.
            ///
            /// Translates the miss into
            /// [`ExecError::Driver`]\([`sqlx::Error::RowNotFound`])\)
            /// so callers can `?`-bubble straight through the typical
            /// `ExecError` error chain.
            ///
            /// # Errors
            /// As [`Self::find`]; additionally
            /// [`sqlx::Error::RowNotFound`] when no row matches.
            ///
            /// [`ExecError::Driver`]: rustango::sql::ExecError::Driver
            /// [`sqlx::Error::RowNotFound`]: rustango::sql::sqlx::Error::RowNotFound
            pub async fn find_or_fail(
                pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError> {
                match Self::find(pk, pool).await? {
                    ::core::option::Option::Some(_row) => ::core::result::Result::Ok(_row),
                    ::core::option::Option::None => ::core::result::Result::Err(
                        #root::__rt::sql::ExecError::Driver(
                            #root::__rt::sql::sqlx::Error::RowNotFound,
                        ),
                    ),
                }
            }

            /// Look up multiple rows by primary key, **failing** if
            /// any requested PK is missing. Eloquent
            /// `Model::findOrFail([1, 2, 3])` parity. Returns rows in
            /// inventory order (NOT request order — same as
            /// [`Self::find_many`]).
            ///
            /// Empty `pks` returns an empty `Vec` (no rows requested
            /// → nothing to fail on).
            ///
            /// Differs from [`Self::find_many`] in that this method
            /// requires every PK to resolve. If even one is missing,
            /// the call surfaces `sqlx::Error::RowNotFound` (wrapped
            /// in `ExecError::Driver`). A key counts as found when the
            /// database matches it to a row, so repeats and keys its
            /// collation folds together (`abc` / `ABC` on MySQL) pass.
            ///
            /// # Errors
            /// As [`Self::find_many`], plus `RowNotFound` when a
            /// requested PK matches no row.
            pub async fn find_many_or_fail<V>(
                pks: impl ::core::iter::IntoIterator<Item = V>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<Self>,
                #root::__rt::sql::ExecError,
            >
            where
                V: ::core::convert::Into<#root::__rt::core::SqlValue>,
            {
                let _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                    pks.into_iter().map(::core::convert::Into::into).collect();
                if _values.is_empty() {
                    return ::core::result::Result::Ok(::std::vec::Vec::new());
                }
                use #root::__rt::sql::ExistsPool as _;
                let mut _seen: ::std::collections::HashSet<
                    ::std::string::String,
                > = ::std::collections::HashSet::new();
                let mut _keys: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                    ::std::vec::Vec::new();
                for v in &_values {
                    if _seen.insert(v.to_display_string()) {
                        _keys.push(::core::clone::Clone::clone(v));
                    }
                }
                let _rows = Self::find_many(_values, pool).await?;
                let _found: ::std::collections::HashSet<::std::string::String> = _rows
                    .iter()
                    .map(|r| r.__rustango_pk_value().to_display_string())
                    .collect();
                // A key with no exact twin among the rows may still match one
                // under the column's collation: the database decides.
                for _key in _keys {
                    if _found.contains(&_key.to_display_string()) {
                        continue;
                    }
                    let _hit = #root::__rt::query::QuerySet::<Self>::default()
                        .where_key(_key)
                        .exists(pool)
                        .await?;
                    if !_hit {
                        return ::core::result::Result::Err(
                            #root::__rt::sql::ExecError::Driver(
                                #root::__rt::sql::sqlx::Error::RowNotFound,
                            ),
                        );
                    }
                }
                ::core::result::Result::Ok(_rows)
            }

            /// Find by primary key or run `fallback` to produce a
            /// default row to return. Eloquent
            /// `Model::findOr($pk, fn() => …)` parity.
            ///
            /// Unlike [`Self::find_or_fail`] (which raises on
            /// miss), this is the "give me something sensible"
            /// branch: typical use is "fetch the user's row, else
            /// fall back to an anonymous/guest stub".
            ///
            /// `fallback` runs only when no row matches — the DB
            /// round-trip happens unconditionally.
            ///
            /// # Errors
            /// As [`Self::find`].
            pub async fn find_or<F>(
                pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
                fallback: F,
            ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError>
            where
                F: ::core::ops::FnOnce() -> Self,
            {
                ::core::result::Result::Ok(
                    Self::find(pk, pool).await?.unwrap_or_else(fallback),
                )
            }

            /// Same as [`Self::find_or`] but also returns a `bool`
            /// indicating whether the row was found in the DB
            /// (`true`) or freshly built from `fallback` (`false`).
            /// Eloquent `Model::findOrNew($pk, [attrs])` parity —
            /// in PHP the returned model also exposes `->exists`;
            /// here that's surfaced as the second tuple element.
            ///
            /// Useful for edit-or-create form handlers where the
            /// caller needs to know whether to PATCH or POST when
            /// the user submits the form.
            ///
            /// # Errors
            /// As [`Self::find`].
            pub async fn find_or_new<F>(
                pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
                fallback: F,
            ) -> ::core::result::Result<(Self, bool), #root::__rt::sql::ExecError>
            where
                F: ::core::ops::FnOnce() -> Self,
            {
                match Self::find(pk, pool).await? {
                    ::core::option::Option::Some(_row) => ::core::result::Result::Ok((_row, true)),
                    ::core::option::Option::None => {
                        ::core::result::Result::Ok((fallback(), false))
                    }
                }
            }

            /// Eloquent `Model::findOrCreate(pk, defaults)` — like
            /// [`Self::find_or_new`] but **persists** the new row
            /// when the PK isn't found. Returns `(row, exists: bool)`
            /// — `exists=true` when the PK was found,
            /// `false` when a fresh row was inserted.
            ///
            /// ```ignore
            /// let (post, found) = Post::find_or_insert(
            ///     pk,
            ///     &pool,
            ///     || Post { id: Auto::default(), title: "new".into() },
            /// ).await?;
            /// // `found` true → returned existing row;
            /// // `found` false → fallback was inserted, `post.id` populated.
            /// ```
            ///
            /// **Caveat**: two concurrent calls that both miss the
            /// find can both INSERT, violating uniqueness. Wrap in a
            /// transaction or rely on a UNIQUE constraint + handle
            /// the conflict error if you need race-free semantics.
            ///
            /// # Errors
            /// As [`Self::find`] and [`Self::save`].
            pub async fn find_or_insert<F>(
                pk: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
                fallback: F,
            ) -> ::core::result::Result<(Self, bool), #root::__rt::sql::ExecError>
            where
                F: ::core::ops::FnOnce() -> Self,
            {
                if let ::core::option::Option::Some(_row) = Self::find(pk, pool).await? {
                    return ::core::result::Result::Ok((_row, true));
                }
                let mut _new = fallback();
                _new.save(pool).await?;
                ::core::result::Result::Ok((_new, false))
            }

            /// Fetch the first row of the table, or run `fallback`
            /// when the table is empty. Eloquent
            /// `Model::firstOr(fn() => …)` parity.
            ///
            /// # Errors
            /// As [`Self::first`].
            pub async fn first_or<F>(
                pool: &#root::__rt::sql::Pool,
                fallback: F,
            ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError>
            where
                F: ::core::ops::FnOnce() -> Self,
            {
                // Route through the queryset rather than `Self::first`,
                // which is suppressed on models with a field named
                // `first` (field/shortcut collision guard).
                ::core::result::Result::Ok(
                    #root::__rt::query::QuerySet::<Self>::default()
                        .first(pool)
                        .await?
                        .unwrap_or_else(fallback),
                )
            }

            /// Fetch exactly one row matching `<col> = <val>`. Errors
            /// when zero rows match (`ExecError::Driver(RowNotFound)`)
            /// or more than one matches
            /// (`ExecError::Query(QueryError::Sql(MultipleRowsReturned))`).
            /// Eloquent `Model::sole($col, $val)` parity.
            ///
            /// # Errors
            /// As [`Self::where_`] plus the explicit
            /// `RowNotFound` / `MultipleRowsReturned` cases above.
            pub async fn sole(
                col: &str,
                val: impl ::core::convert::Into<#root::__rt::core::SqlValue>,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<Self, #root::__rt::sql::ExecError> {
                let mut _rows = Self::where_(col, val, pool).await?;
                match _rows.len() {
                    0 => ::core::result::Result::Err(
                        #root::__rt::sql::ExecError::Driver(
                            #root::__rt::sql::sqlx::Error::RowNotFound,
                        ),
                    ),
                    1 => ::core::result::Result::Ok(_rows.remove(0)),
                    n => ::core::result::Result::Err(
                        #root::__rt::sql::ExecError::MultipleRowsReturned {
                            op: "sole",
                            table: <Self as #root::__rt::core::Model>::SCHEMA.name,
                            count: n,
                        },
                    ),
                }
            }
        }
    } else {
        quote!()
    };

    // `_tx` family: the shared `__rustango_*_exec` bodies on an open
    // `PoolTx`; an audited model writes its snapshot entry in the same tx.
    let tx_emit = |op: TokenStream2| -> TokenStream2 {
        if audited_fields.is_some() && primary_key.is_some() {
            quote! {
                #root::__rt::audit::__emit_many_tx(
                    tx,
                    &[self.__rustango_audit_entry(#root::__rt::audit::AuditOp::#op)],
                )
                .await?;
            }
        } else {
            quote!()
        }
    };
    let tx_insert_method = {
        let self_ref = if fields.has_auto {
            quote!(&mut self)
        } else {
            quote!(&self)
        };
        let emit = tx_emit(quote!(Create));
        let refuse_pkless = if audited_fields.is_some() && primary_key.is_none() {
            quote! {
                return ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                    table: <Self as #root::__rt::core::Model>::SCHEMA.table,
                });
            }
        } else {
            quote!()
        };
        quote! {
            /// Insert this row inside an open transaction; an audited model
            /// writes its audit row there too.
            ///
            /// # Errors
            /// As [`Self::insert`].
            #[allow(unreachable_code)]
            pub async fn insert_tx(
                #self_ref,
                tx: &mut #root::__rt::sql::PoolTx<'_>,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_pkless
                self.__rustango_insert_exec(&mut *tx).await?;
                #emit
                ::core::result::Result::Ok(())
            }
        }
    };
    let tx_save_method = if let Some((pk_ident, _)) = primary_key {
        let emit_create = tx_emit(quote!(Create));
        let emit_update = tx_emit(quote!(Update));
        let was_unset = if fields.pk_is_auto {
            quote!(matches!(self.#pk_ident, #root::__rt::sql::Auto::Unset))
        } else {
            quote!(false)
        };
        quote! {
            /// Save this row inside an open transaction; an audited model
            /// writes its audit row there too.
            ///
            /// # Errors
            /// As [`Self::save`].
            pub async fn save_tx(
                &mut self,
                tx: &mut #root::__rt::sql::PoolTx<'_>,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _was_unset = #was_unset;
                let _n = self.__rustango_save_exec(&mut *tx).await?;
                if _n > 0 {
                    if _was_unset {
                        #emit_create
                    } else {
                        #emit_update
                    }
                }
                ::core::result::Result::Ok(_n)
            }
        }
    } else {
        quote!()
    };
    let tx_delete_method = if primary_key.is_some() {
        let emit = tx_emit(quote!(Delete));
        quote! {
            /// Delete this row inside an open transaction; an audited model
            /// writes its audit row there too.
            ///
            /// # Errors
            /// As [`Self::delete`].
            pub async fn delete_tx(
                &self,
                tx: &mut #root::__rt::sql::PoolTx<'_>,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _n = self.__rustango_delete_exec(&mut *tx).await?;
                if _n > 0 {
                    #emit
                }
                ::core::result::Result::Ok(_n)
            }
        }
    } else {
        quote!()
    };

    // The one statement-level write path: `_on` (refusing audited models)
    // and `_tx` share these `__rustango_*_exec` bodies; non-audited `&Pool`
    // methods forward to them too.
    let refuse = |method: &str| -> TokenStream2 {
        let reason = format!("`{method}` cannot audit; use the `&Pool` method");
        quote!(#root::__rt::sql::__macro_internals::refuse_audited::<Self>(#reason)?;)
    };
    let refuse_save = refuse("save_on");
    let save_method = if let Some((pk_ident, pk_column)) = primary_key {
        let pk_column_lit = pk_column.as_str();
        let assignments = &fields.update_assignments;
        let dispatch_unset = if fields.pk_is_auto {
            quote! {
                if matches!(self.#pk_ident, #root::__rt::sql::Auto::Unset) {
                    return self.__rustango_insert_exec(_executor).await.map(|()| 1u64);
                }
            }
        } else {
            quote!()
        };
        let write = restore_auto_now_unless(
            &fields.auto_now_idents,
            &save_ret,
            &save_keep,
            &quote! {
                let _query = #root::__rt::core::UpdateQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    ::std::vec![ #( #assignments ),* ],
                    #root::__rt::core::WhereExpr::Predicate(#root::__rt::core::Filter::new(
                        #pk_column_lit,
                        #root::__rt::core::Op::Eq,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#pk_ident)
                        ),
                    )),
                );
                #root::__rt::sql::__macro_internals::update_on(_executor, &_query)
                    .await
                    .and_then(#root::__rt::sql::__macro_internals::row_saved)
            },
        );
        let write_if = restore_auto_now_unless(
            &fields.auto_now_idents,
            &save_ret,
            &save_keep,
            &quote! {
                let _query = self.__rustango_save_if_query(_column, _expected)?;
                #root::__rt::sql::__macro_internals::update_on(_executor, &_query).await
            },
        );
        let require_pk = require_pk_tokens(&root, pk_ident, fields.pk_is_auto);
        let refuse_save_if = refuse("save_if_on");
        let save_if = quote! {
            /// [`Self::save_if`] on any [`#root::sql::SqlExecutor`]. An
            /// audited model refuses it: use [`Self::save_if`].
            ///
            /// # Errors
            /// As [`Self::save_if`].
            pub async fn save_if_on<
                '_c,
                _E: #root::__rt::sql::SqlExecutor<'_c>,
                C: #root::__rt::core::Column<Model = Self>,
            >(
                &mut self,
                _executor: _E,
                column: C,
                expected: impl ::core::convert::Into<C::Value>,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #refuse_save_if
                self.__rustango_save_if_exec(_executor, column, #expected_value).await
            }

            #[doc(hidden)]
            pub async fn __rustango_save_if_exec<
                '_c,
                _E: #root::__rt::sql::SqlExecutor<'_c>,
                C: #root::__rt::core::Column<Model = Self>,
            >(
                &mut self,
                _executor: _E,
                _column: C,
                _expected: #root::__rt::core::SqlValue,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #write_if
            }

            /// The save's `UPDATE`, keyed on the PK and on `C` holding `expected`.
            #[doc(hidden)]
            pub fn __rustango_save_if_query<C: #root::__rt::core::Column<Model = Self>>(
                &mut self,
                _column: C,
                expected: #root::__rt::core::SqlValue,
            ) -> ::core::result::Result<#root::__rt::core::UpdateQuery, #root::__rt::sql::ExecError> {
                #require_pk
                let column = <C as #root::__rt::core::Column>::COLUMN;
                let _guard = if matches!(expected, #root::__rt::core::SqlValue::Null) {
                    #root::__rt::core::Filter::new(
                        column,
                        #root::__rt::core::Op::IsNull,
                        #root::__rt::core::SqlValue::Bool(true),
                    )
                } else {
                    #root::__rt::core::Filter::new(column, #root::__rt::core::Op::SameInstant, expected)
                };
                ::core::result::Result::Ok(#root::__rt::core::UpdateQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    ::std::vec![ #( #assignments ),* ],
                    #root::__rt::core::WhereExpr::and_predicates(::std::vec![
                        #root::__rt::core::Filter::new(
                            #pk_column_lit,
                            #root::__rt::core::Op::Eq,
                            ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                                ::core::clone::Clone::clone(&self.#pk_ident)
                            ),
                        ),
                        _guard,
                    ]),
                ))
            }
        };
        let upsert = if fields.pk_is_auto {
            let upsert_cols = &fields.upsert_update_columns;
            let upsert_pushes = &fields.insert_pushes;
            let (gen_idents, gen_cols): (Vec<_>, Vec<_>) =
                fields.uuid_v7_fields.iter().cloned().unzip();
            // A `unique_together` hit keeps the stored row's id, so a
            // Rust-filled PK is read back (the one `Auto` not in `returning_cols`).
            let pk_readback = upsert_unique.is_some() && gen_cols.contains(&pk_column);
            let mut upsert_returning = fields.returning_cols.clone();
            if pk_readback {
                upsert_returning.push(quote!(#pk_column));
            }
            // A conflict keeps the stored `auto_now_add`, so read it back too.
            // Only a DoUpdate conflict returns a row; DoNothing must stay Ok.
            if !fields.upsert_update_columns.is_empty() {
                upsert_returning.extend(fields.stamp_fields.iter().map(|(_, c)| quote!(#c)));
            }
            let readback_guard = if pk_readback {
                quote! {
                    #root::__rt::sql::__macro_internals::refuse_unreadable_pk(
                        &_executor, <Self as #root::__rt::core::Model>::SCHEMA,
                    )?;
                }
            } else {
                quote!()
            };
            let readback_assign = if pk_readback {
                quote! {
                    self.#pk_ident = #root::__rt::sql::Auto::Set(
                        #root::__rt::sql::__macro_internals::returned_uuid(
                            <Self as #root::__rt::core::Model>::SCHEMA, &_row,
                        )?,
                    );
                }
            } else {
                quote!()
            };
            let auto_now_idents = &fields.auto_now_idents;
            // Prefer the first `unique_together`: a server-assigned PK never
            // collides, so a PK-only target would always insert.
            let upsert_target_columns: Vec<String> =
                upsert_unique.map_or_else(|| vec![pk_column.clone()], <[String]>::to_vec);
            let upsert_target_lits = upsert_target_columns
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            let conflict_clause = if fields.upsert_update_columns.is_empty() {
                quote!(#root::__rt::core::ConflictClause::DoNothing)
            } else {
                quote!(#root::__rt::core::ConflictClause::DoUpdate {
                    target: ::std::vec![ #( #upsert_target_lits ),* ],
                    update_columns: ::std::vec![ #( #upsert_cols ),* ],
                })
            };
            let unit_ret = quote!(::core::result::Result<(), #root::__rt::sql::ExecError>);
            let unit_keep = quote!(_saved.is_ok());
            let exec_body = restore_auto_now_unless(
                auto_now_idents,
                &unit_ret,
                &unit_keep,
                &quote! {
                    let _query = self.__rustango_upsert_query();
                    // Every `Auto` filled Rust-side: nothing to read back.
                    if _query.returning.is_empty() {
                        return #root::__rt::sql::__macro_internals::insert_owned_on(_executor, _query)
                            .await;
                    }
                    #readback_guard
                    let _row = #root::__rt::sql::__macro_internals::insert_returning_on(
                        _executor, _query,
                    )
                    .await?;
                    #readback_assign
                    #root::__rt::sql::apply_auto_pk(_row, self)
                },
            );
            let pool_body = if audited_fields.is_some() {
                restore_auto_now_unless(
                    auto_now_idents,
                    &unit_ret,
                    &unit_keep,
                    &quote! {
                        let _query = self.__rustango_upsert_query();
                        #root::__rt::audit::insert_one_with_audit(pool, &_query, self, |_m: &Self, _op| {
                            _m.__rustango_audit_entry(_op)
                        })
                        .await
                    },
                )
            } else {
                quote!(self.__rustango_upsert_exec(pool).await)
            };
            let refuse_upsert = refuse("upsert_on");
            quote! {
                /// Insert this row, or update the row it conflicts with: one
                /// `INSERT … ON CONFLICT` (MySQL: `ON DUPLICATE KEY UPDATE`).
                /// The target is the first `unique_together`, else the PK.
                /// Fills the `Auto<T>` fields from the written row. MySQL has no
                /// `RETURNING`, so a model with `auto_now_add` columns pays one
                /// extra `SELECT` by PK, on the same connection, to read them.
                ///
                /// # Errors
                /// As [`Self::insert`].
                pub async fn upsert(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #pool_body
                }

                /// [`Self::upsert`] on any [`#root::sql::SqlExecutor`]. An
                /// audited model refuses it: use [`Self::upsert`].
                ///
                /// # Errors
                /// As [`Self::upsert`].
                pub async fn upsert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                    &mut self,
                    _executor: _E,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #refuse_upsert
                    self.__rustango_upsert_exec(_executor).await
                }

                #[doc(hidden)]
                pub async fn __rustango_upsert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                    &mut self,
                    _executor: _E,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #exec_body
                }

                /// The upsert statement; stamps `auto_now` like `save`.
                #[doc(hidden)]
                pub fn __rustango_upsert_query(&mut self) -> #root::__rt::core::InsertQuery {
                    let mut _columns: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
                    let mut _values: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                        ::std::vec::Vec::new();
                    #[allow(unused_mut)]
                    let mut _generated: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
                    #(
                        if matches!(&self.#gen_idents, #root::__rt::sql::Auto::Unset) {
                            _generated.push(#gen_cols);
                        }
                    )*
                    #( self.#auto_now_idents = #root::__rt::sql::Auto::Set(#root::__rt::sql::__macro_internals::now_micros()); )*
                    #( #upsert_pushes )*
                    #root::__rt::core::InsertQuery::new(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        _columns,
                        _values,
                    )
                    .returning(::std::vec![ #( #upsert_returning ),* ])
                    .on_conflict(#conflict_clause)
                    .generated(_generated)
                }
            }
        } else {
            quote!()
        };
        Some(quote! {
            /// [`Self::save`] on any [`#root::sql::SqlExecutor`]: a held
            /// `PoolConn`, a `PoolTx`, a tenant connection or a Postgres sqlx
            /// executor. An audited model refuses it: use [`Self::save`].
            ///
            /// # Errors
            /// As [`Self::save`].
            pub async fn save_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #refuse_save
                self.__rustango_save_exec(_executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_save_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #dispatch_unset
                #write
            }

            #save_if

            #upsert
        })
    } else {
        None
    };

    let pk_methods = primary_key.map(|(pk_ident, pk_column)| {
        let pk_column_lit = pk_column.as_str();
        let refuse_delete = refuse("delete_on");
        // Optional `soft_delete_on` / `restore_on` companions when the
        // model has a `#[rustango(soft_delete)]` column. They land
        // alongside the regular `delete_on` so callers have both
        // options — a hard delete (audit-tracked as a real DELETE) and
        // a logical delete (audit-tracked as an UPDATE setting the
        // deleted_at column to NOW()).
        let soft_delete_methods = if let Some(col) = fields.soft_delete_column.as_deref() {
            let col_lit = col;
            let sd_field_ident = fields
                .soft_delete_field_ident
                .clone()
                .expect("soft_delete_column without ident");
            let refuse_soft_delete = refuse("soft_delete_on");
            let refuse_restore = refuse("restore_on");
            // `self` takes the written value, so a later `save` keeps it.
            let mark_deleted = quote! {
                if _n > 0 {
                    self.#sd_field_ident = ::core::option::Option::Some(_now);
                }
            };
            let mark_restored = quote! {
                if _n > 0 {
                    self.#sd_field_ident = ::core::option::Option::None;
                }
            };
            quote! {
                /// Soft-delete this row on any [`#root::sql::SqlExecutor`]: set
                /// its `#[rustango(soft_delete)]` column to now. An audited
                /// model refuses it: use [`Self::soft_delete`].
                ///
                /// # Errors
                /// As [`Self::delete`].
                pub async fn soft_delete_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                    &mut self,
                    _executor: _E,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    #refuse_soft_delete
                    let _now = #root::__rt::sql::__macro_internals::now_micros();
                    let _query = #root::__rt::soft_delete::__mark_query(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        #col_lit,
                        #pk_column_lit,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#pk_ident)
                        ),
                        ::core::option::Option::Some(_now),
                    );
                    let _n = #root::__rt::sql::__macro_internals::update_on(_executor, &_query).await?;
                    #mark_deleted
                    ::core::result::Result::Ok(_n)
                }

                /// Inverse of [`Self::soft_delete_on`]: clear the soft-delete
                /// column. An audited model refuses it: use [`Self::restore`].
                ///
                /// # Errors
                /// As [`Self::delete`].
                pub async fn restore_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                    &mut self,
                    _executor: _E,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    #refuse_restore
                    let _query = #root::__rt::soft_delete::__mark_query(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        #col_lit,
                        #pk_column_lit,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#pk_ident)
                        ),
                        ::core::option::Option::None,
                    );
                    let _n = #root::__rt::sql::__macro_internals::update_on(_executor, &_query).await?;
                    #mark_restored
                    ::core::result::Result::Ok(_n)
                }

                /// Soft-delete this row on any backend. Eloquent `Model::delete()` semantics on
                /// soft-delete-enabled models (closes #821 partial).
                ///
                /// Sets the `#[rustango(soft_delete)]` column to
                /// `NOW()` on every backend. Query helpers
                /// (`QuerySet::active()` / `only_trashed()`,
                /// `soft_delete::active_filter` /
                /// `compose_with_active`) filter trashed rows out by
                /// reading `IS NULL` on the same column. Keyed on the PK;
                /// global scopes do not apply. When a row changed, `self`
                /// takes the stamp too, so a later `save` keeps it.
                ///
                /// # Errors
                /// As [`#root::sql::update_pool`].
                pub async fn soft_delete(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    let _now = #root::__rt::sql::__macro_internals::now_micros();
                    let _query = #root::__rt::soft_delete::__mark_query(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        #col_lit,
                        #pk_column_lit,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#pk_ident)
                        ),
                        ::core::option::Option::Some(_now),
                    );
                    let _n = { #pool_softdelete_run }?;
                    #mark_deleted
                    ::core::result::Result::Ok(_n)
                }

                /// Tri-dialect counterpart of [`Self::restore_on`].
                /// Clears the `#[rustango(soft_delete)]` column back
                /// to `NULL`, marking the row live again. Eloquent
                /// `Model::restore()` parity. Keyed on the PK; global
                /// scopes do not apply. When a row changed, `self` is
                /// cleared too.
                ///
                /// # Errors
                /// As [`#root::sql::update_pool`].
                pub async fn restore(
                    &mut self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    let _query = #root::__rt::soft_delete::__mark_query(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        #col_lit,
                        #pk_column_lit,
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#pk_ident)
                        ),
                        ::core::option::Option::None,
                    );
                    let _n = { #pool_restore_run }?;
                    #mark_restored
                    ::core::result::Result::Ok(_n)
                }

                /// Hard-delete this row, ignoring the soft-delete
                /// column. Eloquent `Model::forceDelete()` parity —
                /// the escape hatch when you need to actually purge
                /// data (GDPR, fixture cleanup, etc.).
                ///
                /// Equivalent to [`Self::delete_pool`] (the framework's
                /// non-soft delete) — exposed under the Eloquent name
                /// for muscle-memory + so soft-delete-enabled models
                /// have all three operations (soft / restore / force)
                /// in one place.
                ///
                /// # Errors
                /// As [`Self::delete_pool`].
                pub async fn force_delete(
                    &self,
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    Self::delete(self, pool).await
                }

                /// Returns `true` when this row is soft-deleted (its
                /// `#[rustango(soft_delete)]` column is currently
                /// set — Eloquent `$model->trashed()` parity).
                ///
                /// Pure in-memory predicate over `&self`; does not
                /// hit the database. Useful in admin/template code
                /// like `{% if post.trashed() %}…{% endif %}` and in
                /// guard clauses on restore/force-delete flows.
                pub fn trashed(&self) -> bool {
                    ::core::option::Option::is_some(&self.#sd_field_ident)
                }

                /// Fetch every row whose `#[rustango(soft_delete)]`
                /// column is `NULL` (a.k.a. the live, non-trashed
                /// rows). Eloquent's default `Model::all()` behavior on
                /// a soft-delete model (Eloquent auto-scopes trashed
                /// rows out; rustango doesn't have auto-scoping yet —
                /// see issue #820 — so this is the explicit shortcut).
                ///
                /// One-liner over `QuerySet::<Self>::default()
                /// .active().fetch(pool)`. Closes #821 partial.
                ///
                /// # Errors
                /// As [`#root::sql::FetcherPool::fetch`].
                pub async fn active(
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::std::vec::Vec<Self>,
                    #root::__rt::sql::ExecError,
                > {
                    use #root::__rt::sql::FetcherPool as _;
                    #root::__rt::query::QuerySet::<Self>::default()
                        .active()
                        .fetch(pool)
                        .await
                }

                /// Fetch ONLY soft-deleted rows. Eloquent
                /// `Model::onlyTrashed()->get()` parity — drives the
                /// admin "Trash" page, restore flows, GDPR purge
                /// scans, etc.
                ///
                /// One-liner over `QuerySet::<Self>::default()
                /// .only_trashed().fetch(pool)`. Closes #821
                /// partial.
                ///
                /// # Errors
                /// As [`#root::sql::FetcherPool::fetch`].
                pub async fn only_trashed(
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::std::vec::Vec<Self>,
                    #root::__rt::sql::ExecError,
                > {
                    use #root::__rt::sql::FetcherPool as _;
                    #root::__rt::query::QuerySet::<Self>::default()
                        .only_trashed()
                        .fetch(pool)
                        .await
                }

                /// Fetch every row, both live and soft-deleted.
                /// Eloquent `Model::withTrashed()->get()` parity.
                ///
                /// Today every queryset already includes trashed rows
                /// (rustango has no global-scope tracking yet — issue
                /// #820), so this is functionally equivalent to
                /// [`Self::all`]. Exposed as a named shortcut so
                /// soft-delete-aware code reads `Model::with_trashed_pool`
                /// rather than `Model::all_pool` — keeps intent visible
                /// in callers and stays correct when auto-scoping lands.
                ///
                /// Closes #821 partial.
                ///
                /// # Errors
                /// As [`#root::sql::FetcherPool::fetch`].
                pub async fn with_trashed(
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<
                    ::std::vec::Vec<Self>,
                    #root::__rt::sql::ExecError,
                > {
                    use #root::__rt::sql::FetcherPool as _;
                    #root::__rt::query::QuerySet::<Self>::default()
                        .with_trashed()
                        .fetch(pool)
                        .await
                }

            }
        } else {
            quote!()
        };
        quote! {

            /// [`Self::delete`] on any [`#root::sql::SqlExecutor`]. An audited
            /// model refuses it: use [`Self::delete`].
            ///
            /// # Errors
            /// As [`Self::delete`].
            pub async fn delete_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &self,
                _executor: _E,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                #refuse_delete
                self.__rustango_delete_exec(_executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_delete_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &self,
                _executor: _E,
            ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                let _query = #root::__rt::core::DeleteQuery::by_pk(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    #pk_column_lit,
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#pk_ident)
                    ),
                );
                #root::__rt::sql::__macro_internals::delete_on(_executor, &_query).await
            }

            #pool_delete_method
            #pool_insert_method
            #audit_entry_method
            #pool_save_method
            #refresh_replicate_methods
            #tx_delete_method
            #tx_insert_method
            #tx_save_method
            #soft_delete_methods

            /// Returns `true` when `other` represents the same DB
            /// row as `self` — i.e. their primary keys compare
            /// equal. Eloquent `$model->is($other)` parity.
            ///
            /// Because both arguments are typed `&Self`, the
            /// model/table check is automatic — `Post::is` cannot
            /// be invoked against a `Comment` at compile time. Only
            /// the PK has to be compared at runtime.
            pub fn is(&self, other: &Self) -> bool {
                self.#pk_ident == other.#pk_ident
            }

            /// Inverse of [`Self::is`]. Eloquent `$model->isNot($other)`
            /// parity.
            pub fn is_not(&self, other: &Self) -> bool {
                self.#pk_ident != other.#pk_ident
            }

            /// Returns this row's primary-key value as an
            /// [`#root::core::SqlValue`]. Eloquent
            /// `$model->getKey()` parity.
            ///
            /// Useful when you need to thread the PK through a
            /// generic `Into<SqlValue>`-bound API without knowing the
            /// concrete PK type (`i64` vs `Uuid` vs `String`).
            #[must_use]
            pub fn get_key(&self) -> #root::__rt::core::SqlValue {
                ::core::convert::Into::into(::core::clone::Clone::clone(&self.#pk_ident))
            }

        }
    });

    let refuse_insert = refuse("insert_on");
    // The audited `insert` is built with the PK methods; an audited model
    // without a PK has no row to name, so its insert refuses.
    let audited_insert = audited_fields.is_some() && primary_key.is_some();
    let insert_pool_body = if audited_fields.is_some() {
        quote! {
            ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                table: <Self as #root::__rt::core::Model>::SCHEMA.table,
            })
        }
    } else {
        quote!(self.__rustango_insert_exec(pool).await)
    };
    let plain_insert_auto = if audited_insert {
        quote!()
    } else {
        quote! {
            /// Insert this row on any backend, reading each `Auto` field
            /// back from the written row.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for SQL-writing or driver failures.
            pub async fn insert(
                &mut self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #insert_pool_body
            }
        }
    };
    let plain_insert_plain = if audited_insert {
        quote!()
    } else {
        quote! {
            /// Insert this row on any backend.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for SQL-writing or driver failures.
            pub async fn insert(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #insert_pool_body
            }
        }
    };
    let insert_method = if fields.has_auto {
        let pushes = &fields.insert_pushes;
        let returning_cols = &fields.returning_cols;
        quote! {
            #plain_insert_auto
            /// [`Self::insert`] on any [`#root::sql::SqlExecutor`]. An audited
            /// model refuses it: use [`Self::insert`].
            ///
            /// # Errors
            /// As [`Self::insert`].
            pub async fn insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_insert
                self.__rustango_insert_exec(_executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &mut self,
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                let _query = self.__rustango_insert_query();
                // Every `Auto` filled Rust-side: nothing to read back.
                if _query.returning.is_empty() {
                    return #root::__rt::sql::__macro_internals::insert_owned_on(_executor, _query).await;
                }
                let _row = #root::__rt::sql::__macro_internals::insert_returning_on(
                    _executor, _query,
                )
                .await?;
                #root::__rt::sql::apply_auto_pk(_row, self)
            }

            /// The INSERT for this row; fills Rust-side `Auto` values first.
            #[doc(hidden)]
            pub fn __rustango_insert_query(&mut self) -> #root::__rt::core::InsertQuery {
                let mut _columns: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
                let mut _values: ::std::vec::Vec<#root::__rt::core::SqlValue> = ::std::vec::Vec::new();
                #( #pushes )*
                #root::__rt::core::InsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    _columns,
                    _values,
                )
                .returning(::std::vec![ #( #returning_cols ),* ])
            }

        }
    } else {
        let insert_columns = &fields.insert_columns;
        let insert_values = &fields.insert_values;
        quote! {
            #plain_insert_plain
            /// [`Self::insert`] on any [`#root::sql::SqlExecutor`]. An audited
            /// model refuses it: use [`Self::insert`].
            ///
            /// # Errors
            /// As [`Self::insert`].
            pub async fn insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &self,
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_insert
                self.__rustango_insert_exec(_executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                &self,
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #root::__rt::sql::__macro_internals::insert_owned_on(
                    _executor,
                    self.__rustango_insert_query(),
                )
                .await
            }

            /// The INSERT for this row.
            #[doc(hidden)]
            pub fn __rustango_insert_query(&self) -> #root::__rt::core::InsertQuery {
                #root::__rt::core::InsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    ::std::vec![ #( #insert_columns ),* ],
                    ::std::vec![ #( #insert_values ),* ],
                )
            }

        }
    };

    // `bulk_insert(&Pool)`: audited models write their rows and one
    // `Create` entry each in one transaction.
    let bulk_pool_body = if audited_fields.is_some() {
        quote! {
            let mut _tx = #root::__rt::sql::__macro_internals::write_tx(pool).await?;
            Self::__rustango_bulk_insert_exec(rows, &mut *_tx).await?;
            // MySQL has no RETURNING: a database-filled PK stays unset.
            if rows.iter().any(|_row| _row.__rustango_audit_pk().is_empty()) {
                return ::core::result::Result::Err(#root::__rt::sql::ExecError::AuditUnsupported {
                    table: <Self as #root::__rt::core::Model>::SCHEMA.table,
                    reason: "MySQL has no RETURNING to read the written rows",
                });
            }
            let _entries: ::std::vec::Vec<#root::__rt::audit::PendingEntry> = rows
                .iter()
                .map(|_row| _row.__rustango_audit_entry(#root::__rt::audit::AuditOp::Create))
                .collect();
            #root::__rt::audit::__emit_many_tx(&mut _tx, &_entries).await?;
            _tx.commit().await?;
            ::core::result::Result::Ok(())
        }
    } else {
        quote!(Self::__rustango_bulk_insert_exec(rows, pool).await)
    };
    let refuse_bulk = refuse("bulk_insert_on");
    let bulk_insert_method = if fields.has_auto {
        let cols_no_auto = &fields.bulk_columns_no_auto;
        let cols_all = &fields.bulk_columns_all;
        let pushes_no_auto = &fields.bulk_pushes_no_auto;
        let pushes_all = &fields.bulk_pushes_all;
        let returning_cols = &fields.returning_cols;
        let uniformity = &fields.bulk_auto_uniformity;
        let fill_in_place = &fields.bulk_fill_in_place;
        // The DB-filled `Auto` picks the path; Rust-filled ones fill per row (#1950).
        let first_auto_ident = fields
            .first_db_auto
            .as_ref()
            .map(|(ident, _)| ident)
            .or(fields.first_auto_ident.as_ref())
            .expect("has_auto implies first_auto_ident is Some");
        quote! {
            /// Bulk-insert `rows`: one statement, or one per chunk in one
            /// transaction past the bind cap. Every row's `Auto<T>` PK must
            /// be `Auto::Unset` (the database fills it) or every one `Set`.
            /// Each row's `Auto` fields are read back from `RETURNING`; MySQL
            /// has none, so it leaves them unset. An empty slice is a no-op.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for validation,
            /// SQL-writing, mixed-Auto rejection, or driver failures.
            pub async fn bulk_insert(
                rows: &mut [Self],
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #bulk_pool_body
            }

            /// [`Self::bulk_insert`] on any [`#root::sql::SqlExecutor`]. An
            /// audited model refuses it: use [`Self::bulk_insert`].
            ///
            /// # Errors
            /// As [`Self::bulk_insert`].
            pub async fn bulk_insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &mut [Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_bulk
                Self::__rustango_bulk_insert_exec(rows, _executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_bulk_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &mut [Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                for _row in rows.iter_mut() {
                    #( #fill_in_place )*
                }
                let (_columns, _all_rows) = Self::__rustango_bulk_rows(rows)?;
                let _query = #root::__rt::core::BulkInsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    _columns,
                    _all_rows,
                )
                .returning(::std::vec![ #( #returning_cols ),* ]);
                let _returned =
                    #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_executor, _query).await?;
                if _returned.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                if _returned.len() != rows.len() {
                    return ::core::result::Result::Err(#root::__rt::sql::ExecError::Sql(
                        #root::__rt::sql::SqlError::BulkInsertReturningMismatch {
                            expected: rows.len(),
                            actual: _returned.len(),
                        },
                    ));
                }
                for (_row, _row_mut) in _returned.into_iter().zip(rows.iter_mut()) {
                    #root::__rt::sql::apply_auto_pk(_row, _row_mut)?;
                }
                ::core::result::Result::Ok(())
            }

            /// Columns and per-row values for every bulk write. A database-filled
            /// `Auto` is left out when every row leaves it `Unset`, written when
            /// every row sets it; a mix is `BulkAutoMixed`.
            #[doc(hidden)]
            pub fn __rustango_bulk_rows(
                rows: &[Self],
            ) -> ::core::result::Result<
                (
                    ::std::vec::Vec<&'static str>,
                    ::std::vec::Vec<::std::vec::Vec<#root::__rt::core::SqlValue>>,
                ),
                #root::__rt::sql::ExecError,
            > {
                let _first_unset = match rows.first() {
                    ::core::option::Option::Some(_r) => {
                        matches!(_r.#first_auto_ident, #root::__rt::sql::Auto::Unset)
                    }
                    ::core::option::Option::None => true,
                };
                #( #uniformity )*
                let mut _all_rows: ::std::vec::Vec<
                    ::std::vec::Vec<#root::__rt::core::SqlValue>,
                > = ::std::vec::Vec::with_capacity(rows.len());
                let _columns: ::std::vec::Vec<&'static str> = if _first_unset {
                    for _row in rows.iter() {
                        let mut _row_vals: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                            ::std::vec::Vec::new();
                        #( #pushes_no_auto )*
                        _all_rows.push(_row_vals);
                    }
                    ::std::vec![ #( #cols_no_auto ),* ]
                } else {
                    for _row in rows.iter() {
                        let mut _row_vals: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                            ::std::vec::Vec::new();
                        #( #pushes_all )*
                        _all_rows.push(_row_vals);
                    }
                    ::std::vec![ #( #cols_all ),* ]
                };
                ::core::result::Result::Ok((_columns, _all_rows))
            }
        }
    } else {
        let cols_all = &fields.bulk_columns_all;
        let pushes_all = &fields.bulk_pushes_all;
        quote! {
            /// Bulk-insert `rows`: one statement, or one per chunk in one
            /// transaction past the bind cap. An empty slice is a no-op.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for validation,
            /// SQL-writing, or driver failures.
            pub async fn bulk_insert(
                rows: &[Self],
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #bulk_pool_body
            }

            /// [`Self::bulk_insert`] on any [`#root::sql::SqlExecutor`]. An
            /// audited model refuses it: use [`Self::bulk_insert`].
            ///
            /// # Errors
            /// As [`Self::bulk_insert`].
            pub async fn bulk_insert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &[Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_bulk
                Self::__rustango_bulk_insert_exec(rows, _executor).await
            }

            #[doc(hidden)]
            pub async fn __rustango_bulk_insert_exec<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &[Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let (_columns, _all_rows) = Self::__rustango_bulk_rows(rows)?;
                let _query = #root::__rt::core::BulkInsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    _columns,
                    _all_rows,
                );
                #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_executor, _query)
                    .await
                    .map(drop)
            }

            /// Columns and per-row values for every bulk write.
            #[doc(hidden)]
            pub fn __rustango_bulk_rows(
                rows: &[Self],
            ) -> ::core::result::Result<
                (
                    ::std::vec::Vec<&'static str>,
                    ::std::vec::Vec<::std::vec::Vec<#root::__rt::core::SqlValue>>,
                ),
                #root::__rt::sql::ExecError,
            > {
                let mut _all_rows: ::std::vec::Vec<
                    ::std::vec::Vec<#root::__rt::core::SqlValue>,
                > = ::std::vec::Vec::with_capacity(rows.len());
                for _row in rows.iter() {
                    let mut _row_vals: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                        ::std::vec::Vec::new();
                    #( #pushes_all )*
                    _all_rows.push(_row_vals);
                }
                ::core::result::Result::Ok((::std::vec![ #( #cols_all ),* ], _all_rows))
            }
        }
    };

    // Tri-dialect `bulk_upsert_pool` — issue #267 / T1.5. Always emitted
    // (no postgres-feature gate); routes through the existing
    // `bulk_insert_pool` + per-dialect conflict writer. Its columns come
    // from `__rustango_bulk_rows`, as `bulk_insert`'s do.
    // Audited models audit each written row; MySQL, with no RETURNING,
    // is refused there (#1747, #1795).
    let run_conflict_bulk_insert = match (audited_fields.is_some(), primary_key.is_some()) {
        (false, _) => quote!(#root::__rt::sql::bulk_insert_pool(pool, &_query).await),
        (true, true) => quote! {
            #root::__rt::audit::bulk_insert_with_audit::<Self>(pool, &_query, |_r: &Self, _op| {
                _r.__rustango_audit_entry(_op)
            })
            .await
        },
        (true, false) => quote! {
            ::core::result::Result::Err(#root::__rt::sql::ExecError::MissingPrimaryKey {
                table: <Self as #root::__rt::core::Model>::SCHEMA.table,
            })
        },
    };
    let refuse_upsert = refuse("bulk_upsert_on");
    let refuse_ignore = refuse("bulk_insert_or_ignore_on");
    let bulk_upsert_pool_method = {
        let (gen_idents, gen_cols): (Vec<_>, Vec<_>) =
            fields.uuid_v7_fields.iter().cloned().unzip();
        quote! {
            /// Tri-dialect bulk insert that updates on conflict — the
            /// "import a batch idempotently" shape. Issue #267 / T1.5.
            ///
            /// Per-row values are extracted and lowered into a
            /// [`#root::core::BulkInsertQuery`] with
            /// `on_conflict = DoUpdate { target, update_columns }`. The
            /// writer dispatches per-dialect:
            /// * Postgres / SQLite: `INSERT … ON CONFLICT (target) DO UPDATE SET col = EXCLUDED.col`
            /// * MySQL: `INSERT … ON DUPLICATE KEY UPDATE col = VALUES(col)`; refused when
            ///   `target` is not the only unique key, since MySQL matches every UNIQUE index
            ///
            /// `target` names the column(s) whose unique constraint
            /// defines the conflict (typically a `unique` or
            /// `unique_together` natural-key column, NOT the `Auto<T>`
            /// PK). `update_cols` names the columns to overwrite on
            /// conflict — every other column is left untouched on the
            /// existing row.
            ///
            /// A database-filled `Auto` PK follows [`Self::bulk_insert`]: all
            /// `Unset` leaves it to the database, all `Set` writes it (so
            /// `target = ["id"]` updates by id), a mix is `BulkAutoMixed`.
            /// Rows repeating a `target` key: the last one wins.
            /// Empty slice is a no-op. On an audited model each written
            /// row gets a `create` or `update` audit row; MySQL refuses it.
            ///
            /// # Errors
            /// Returns [`#root::sql::ExecError`] for validation,
            /// SQL-writing, or driver failures.
            pub async fn bulk_upsert_pool(
                rows: &[Self],
                target: &[&'static str],
                update_cols: &[&'static str],
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let _query = Self::__rustango_bulk_upsert_query(rows, target, update_cols)?;
                #run_conflict_bulk_insert
            }

            /// [`Self::bulk_upsert_pool`] on a [`#root::sql::SqlExecutor`]. An
            /// audited model is refused.
            ///
            /// # Errors
            /// As [`Self::bulk_upsert_pool`].
            pub async fn bulk_upsert_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &[Self],
                target: &[&'static str],
                update_cols: &[&'static str],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_upsert
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let _query = Self::__rustango_bulk_upsert_query(rows, target, update_cols)?;
                #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_executor, _query).await.map(drop)
            }

            #[doc(hidden)]
            fn __rustango_bulk_upsert_query(
                rows: &[Self],
                target: &[&'static str],
                update_cols: &[&'static str],
            ) -> ::core::result::Result<#root::__rt::core::BulkInsertQuery, #root::__rt::sql::ExecError> {
                let (_columns, _all_rows) = Self::__rustango_bulk_rows(rows)?;
                #[allow(unused_mut)]
                let mut _generated: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
                #(
                    if rows.iter().all(|_r| matches!(&_r.#gen_idents, #root::__rt::sql::Auto::Unset)) {
                        _generated.push(#gen_cols);
                    }
                )*
                ::core::result::Result::Ok(#root::__rt::core::BulkInsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    _columns,
                    _all_rows,
                )
                .on_conflict_do_update(target, update_cols)
                .generated(_generated))
            }

            /// Tri-dialect `bulk_create(ignore_conflicts=True)` — silently
            /// skip rows that would violate a unique constraint. Issue
            /// #267 / T1.5. Same per-dialect dispatch as
            /// [`Self::bulk_upsert_pool`] but with `ON CONFLICT … DO
            /// NOTHING` (Postgres / SQLite) / `ON DUPLICATE KEY UPDATE
            /// <pivot> = <pivot>` (MySQL no-op write).
            ///
            /// # Errors
            /// As [`Self::bulk_upsert_pool`].
            pub async fn bulk_insert_or_ignore_pool(
                rows: &[Self],
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let _query = Self::__rustango_bulk_ignore_query(rows)?;
                #run_conflict_bulk_insert
            }

            /// [`Self::bulk_insert_or_ignore_pool`] on a
            /// [`#root::sql::SqlExecutor`]. An audited model is refused.
            ///
            /// # Errors
            /// As [`Self::bulk_insert_or_ignore_pool`].
            pub async fn bulk_insert_or_ignore_on<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                rows: &[Self],
                _executor: _E,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                #refuse_ignore
                if rows.is_empty() {
                    return ::core::result::Result::Ok(());
                }
                let _query = Self::__rustango_bulk_ignore_query(rows)?;
                #root::__rt::sql::__macro_internals::bulk_insert_owned_on(_executor, _query).await.map(drop)
            }

            #[doc(hidden)]
            fn __rustango_bulk_ignore_query(
                rows: &[Self],
            ) -> ::core::result::Result<#root::__rt::core::BulkInsertQuery, #root::__rt::sql::ExecError> {
                let (_columns, _all_rows) = Self::__rustango_bulk_rows(rows)?;
                ::core::result::Result::Ok(#root::__rt::core::BulkInsertQuery::new(
                    <Self as #root::__rt::core::Model>::SCHEMA,
                    _columns,
                    _all_rows,
                )
                .on_conflict_do_nothing())
            }
        }
    };

    // Ergonomic `Model::bulk_update(objs, fields)`.
    // The SQL/IR/executor stack
    // (`BulkUpdateQuery` + `bulk_update_pool` + the per-dialect
    // `write_bulk_update_*` writers) already existed; what was missing
    // was the per-model constructor that maps `&[Self]` + a runtime
    // column list into rows of `[pk, col_vals…]` so callers don't
    // hand-build the IR. Emitted only when the model has a primary key
    // (the PK is the join key and can't itself be updated).
    let bulk_update_rows_run = if audited_fields.is_some() {
        quote!(#root::__rt::audit::bulk_update_with_audit::<Self>(pool, &_query, |_r: &Self| {
            _r.__rustango_audit_entry(#root::__rt::audit::AuditOp::Update)
        })
        .await)
    } else {
        quote!(#root::__rt::sql::bulk_update_pool(pool, &_query).await)
    };
    let bulk_update_method = match &fields.primary_key {
        None => quote! {},
        Some((pk_ident, pk_col)) => {
            // One pair of match arms per non-PK column: a validation arm
            // resolving the runtime name to its `&'static str` column,
            // and a value arm pushing that field off the row.
            let mut col_arms: Vec<TokenStream2> = Vec::new();
            let mut val_arms: Vec<TokenStream2> = Vec::new();
            for entry in &fields.column_entries {
                if &entry.column == pk_col {
                    continue;
                }
                let col = &entry.column;
                let ident = &entry.ident;
                col_arms.push(quote! { #col => #col, });
                val_arms.push(quote! {
                    #col => _row_vals.push(
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&_o.#ident)
                        )
                    ),
                });
            }
            quote! {
                /// Write per-row-different values for the named `fields`
                /// across every object in `objs`, matched by primary key.
                /// Past the backend's bind cap the rows go in batches inside
                /// one transaction, so the update is all or none.
                ///
                /// `fields` names the **columns** to update. The primary
                /// key identifies each row and cannot itself be updated
                /// (pass it and you get
                /// [`#root::core::QueryError::BulkUpdatePrimaryKey`]).
                /// Empty `objs` or `fields` is a no-op returning `0`.
                /// Objects whose PK matches no row are simply not updated.
                /// Returns the number of rows affected.
                ///
                /// Tri-dialect: lowers to a
                /// [`#root::core::BulkUpdateQuery`] and dispatches
                /// per-backend — `UPDATE … FROM (VALUES …)` on Postgres,
                /// a CTE + correlated subquery on SQLite, an inner
                /// `JOIN (VALUES …)` on MySQL.
                ///
                /// # Errors
                /// [`#root::core::QueryError::UnknownField`] for a name
                /// that isn't a column on this model,
                /// [`#root::core::QueryError::BulkUpdatePrimaryKey`] if
                /// `fields` names the PK, or [`#root::sql::ExecError`] for
                /// SQL-writing / driver failures.
                pub async fn bulk_update(
                    objs: &[Self],
                    fields: &[&str],
                    pool: &#root::__rt::sql::Pool,
                ) -> ::core::result::Result<u64, #root::__rt::sql::ExecError> {
                    if objs.is_empty() || fields.is_empty() {
                        return ::core::result::Result::Ok(0);
                    }
                    let _model_name = <Self as #root::__rt::core::Model>::SCHEMA.name;
                    let mut _update_columns: ::std::vec::Vec<&'static str> =
                        ::std::vec::Vec::with_capacity(fields.len());
                    for &_f in fields {
                        let _col: &'static str = match _f {
                            #pk_col => {
                                return ::core::result::Result::Err(
                                    ::core::convert::Into::into(
                                        #root::__rt::core::QueryError::BulkUpdatePrimaryKey {
                                            model: _model_name,
                                            field: ::std::string::ToString::to_string(_f),
                                        }
                                    )
                                );
                            }
                            #( #col_arms )*
                            _ => {
                                return ::core::result::Result::Err(
                                    ::core::convert::Into::into(
                                        #root::__rt::core::QueryError::UnknownField {
                                            model: _model_name,
                                            field: ::std::string::ToString::to_string(_f),
                                        }
                                    )
                                );
                            }
                        };
                        // A model whose only field is the primary key emits no
                        // non-PK arms, so every arm above diverges and this push
                        // is genuinely unreachable — correct, since such a model
                        // has nothing to bulk-update. Scoped to the statement
                        // rather than the fn so a real unreachability elsewhere
                        // in this body still warns. Without it every PK-only
                        // model warns in the *user's* crate, which they cannot
                        // act on (#1290).
                        #[allow(unreachable_code)]
                        _update_columns.push(_col);
                    }
                    let mut _rows: ::std::vec::Vec<
                        ::std::vec::Vec<#root::__rt::core::SqlValue>,
                    > = ::std::vec::Vec::with_capacity(objs.len());
                    for _o in objs.iter() {
                        let mut _row_vals: ::std::vec::Vec<#root::__rt::core::SqlValue> =
                            ::std::vec::Vec::with_capacity(fields.len() + 1);
                        // PK first — the writers expect `[pk, …update cols]`.
                        _row_vals.push(
                            ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                                ::core::clone::Clone::clone(&_o.#pk_ident)
                            )
                        );
                        for &_f in fields {
                            match _f {
                                #( #val_arms )*
                                // Unreachable: every name was validated
                                // against the same arm set above.
                                _ => {}
                            }
                        }
                        _rows.push(_row_vals);
                    }
                    let _query = #root::__rt::core::BulkUpdateQuery::new(
                        <Self as #root::__rt::core::Model>::SCHEMA,
                        _update_columns,
                        _rows,
                    );
                    #bulk_update_rows_run
                }
            }
        }
    };

    let pk_value_helper = primary_key.map(|(pk_ident, _)| {
        quote! {
            /// Hidden runtime accessor for the primary-key value as a
            /// [`SqlValue`]. Used by reverse-relation helpers
            /// (`<parent>::<child>_set`) emitted from sibling models'
            /// FK fields. Not part of the public API.
            #[doc(hidden)]
            pub fn __rustango_pk_value(&self) -> #root::__rt::core::SqlValue {
                ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                    ::core::clone::Clone::clone(&self.#pk_ident)
                )
            }
        }
    });

    let has_pk_value_impl = primary_key.map(|(pk_ident, _)| {
        let column_arms = fields.column_entries.iter().map(|entry| {
            let col = &entry.column;
            let ident = &entry.ident;
            quote! {
                #col => ::core::option::Option::Some(
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#ident)
                    )
                ),
            }
        });
        quote! {
            impl #root::__rt::sql::HasPkValue for #struct_name {
                fn __rustango_pk_value_impl(&self) -> #root::__rt::core::SqlValue {
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        ::core::clone::Clone::clone(&self.#pk_ident)
                    )
                }
                fn __rustango_column_value(
                    &self,
                    column: &str,
                ) -> ::core::option::Option<#root::__rt::core::SqlValue> {
                    match column {
                        #( #column_arms )*
                        _ => ::core::option::Option::None,
                    }
                }
            }
        }
    });

    let fk_pk_access_impl = fk_pk_access_impl_tokens(struct_name, &fields.fk_relations);

    // Slice 17.1 — `AssignAutoPkPool` impl lets `apply_auto_pk`
    // dispatch to the right per-backend body without the macro emitting
    // any `#[cfg(feature = …)]` arm into consumer code. Always emitted
    // so audited models with non-Auto PKs (which still go through
    // `insert_one_with_audit` → `apply_auto_pk`) link.
    let assign_auto_pk_pool_impl = {
        let auto_assigns = &fields.auto_assigns;
        // SQLite ≥ 3.35 supports the same RETURNING shape as Postgres,
        // so the body is structurally identical to `auto_assigns` —
        // only the helper name swaps from `try_get_returning` to
        // `try_get_returning_sqlite` so the closure typechecks against
        // a `SqliteRow` instead of a `PgRow`.
        let auto_assigns_sqlite: Vec<TokenStream2> = fields
            .auto_field_idents
            .iter()
            .map(|(ident, column, uuid)| {
                // A UUID a column default wrote is TEXT, not the 16 bytes sqlx binds.
                if *uuid {
                    return quote! {
                        self.#ident = #root::__rt::sql::Auto::Set(#root::__rt::sql::try_get_flat_sqlite(
                            _returning_row, #column
                        )?);
                    };
                }
                quote! {
                    self.#ident = #root::__rt::sql::try_get_returning_sqlite(
                        _returning_row, #column
                    )?;
                }
            })
            .collect();
        // #1028 — decode each `generated_as` column from the same
        // RETURNING row (PG/SQLite). Plain-typed fields, so the field's
        // own type drives the decode (no `Auto<T>` wrapper).
        let generated_assigns: Vec<TokenStream2> = fields
            .generated_field_idents
            .iter()
            .map(|(ident, column)| {
                quote! {
                    self.#ident = #root::__rt::sql::try_get_returning(_returning_row, #column)?;
                }
            })
            .collect();
        let generated_assigns_sqlite: Vec<TokenStream2> = fields
            .generated_field_idents
            .iter()
            .map(|(ident, column)| {
                quote! {
                    self.#ident = #root::__rt::sql::try_get_returning_sqlite(
                        _returning_row, #column
                    )?;
                }
            })
            .collect();
        // An upsert's `auto_now_add` read-back: only when the row carries it.
        let stamp_assigns: Vec<TokenStream2> = fields
            .stamp_fields
            .iter()
            .map(|(ident, column)| {
                quote! {
                    if #root::__rt::sql::returning_has_pg(_returning_row, #column) {
                        self.#ident = #root::__rt::sql::try_get_returning(_returning_row, #column)?;
                    }
                }
            })
            .collect();
        let stamp_assigns_sqlite: Vec<TokenStream2> = fields
            .stamp_fields
            .iter()
            .map(|(ident, column)| {
                quote! {
                    if #root::__rt::sql::returning_has_sqlite(_returning_row, #column) {
                        self.#ident = #root::__rt::sql::try_get_returning_sqlite(
                            _returning_row, #column
                        )?;
                    }
                }
            })
            .collect();
        let stamp_assigns_my: Vec<TokenStream2> = fields
            .stamp_fields
            .iter()
            .map(|(ident, column)| {
                quote! {
                    self.#ident = #root::__rt::sql::try_get_returning_my(_returning_row, #column)?;
                }
            })
            .collect();
        let mysql_body = if let Some((first, value_ty)) = fields.first_db_auto.as_ref() {
            // The MySQL `LAST_INSERT_ID()` is always i64. Route through
            // `MysqlAutoIdSet` so Auto<i32> narrows safely and
            // Auto<Uuid>/etc. fail to link against MySQL (intended —
            // those models can't use AUTO_INCREMENT). The trait is only
            // touched on the MySQL arm at runtime, so PG-only consumers
            // never see the bound failure.
            //
            // Pre-v0.20: models with multiple `Auto<T>` fields (e.g.
            // Auto<i64> PK + auto_now_add timestamp) errored hard at
            // runtime with "multi-column RETURNING". MySQL has no
            // multi-column RETURNING semantic and a follow-up SELECT
            // would need cross-trait plumbing. Pragmatic shape: succeed
            // with the FIRST Auto field populated from LAST_INSERT_ID();
            // any other Auto fields stay `Auto::Unset`. Callers that
            // need the DB-defaulted timestamp / UUID can re-fetch the
            // row by PK after `save_pool`. Fixes the cookbook chapter
            // 12 dialect divergence.
            quote! {
                let _converted = <#value_ty as #root::__rt::sql::MysqlAutoIdSet>
                    ::rustango_from_mysql_auto_id(_id)?;
                self.#first = #root::__rt::sql::Auto::Set(_converted);
                ::core::result::Result::Ok(())
            }
        } else {
            quote! {
                let _ = _id;
                ::core::result::Result::Ok(())
            }
        };
        quote! {
            impl #root::__rt::sql::AssignAutoPkPool for #struct_name {
                fn __rustango_assign_from_pg_row(
                    &mut self,
                    _returning_row: &#root::__rt::sql::PgReturningRow,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #( #auto_assigns )*
                    #( #generated_assigns )*
                    #( #stamp_assigns )*
                    ::core::result::Result::Ok(())
                }
                fn __rustango_assign_from_mysql_id(
                    &mut self,
                    _id: i64,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #mysql_body
                }
                fn __rustango_assign_from_mysql_row(
                    &mut self,
                    _returning_row: &#root::__rt::sql::MyReturningRow,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #( #stamp_assigns_my )*
                    ::core::result::Result::Ok(())
                }
                fn __rustango_assign_from_sqlite_row(
                    &mut self,
                    _returning_row: &#root::__rt::sql::SqliteReturningRow,
                ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                    #( #auto_assigns_sqlite )*
                    #( #generated_assigns_sqlite )*
                    #( #stamp_assigns_sqlite )*
                    ::core::result::Result::Ok(())
                }
            }
        }
    };

    let from_aliased_row_inits = &fields.from_aliased_row_inits;
    let aliased_row_helper = quote! {
        /// Decode a row's aliased target columns (produced by
        /// `select_related`'s LEFT JOIN) into a fresh instance of
        /// this model. Reads each column via
        /// `format!("{prefix}__{col}")`, matching the alias the
        /// SELECT writer emitted. Slice 9.0d.
        #[doc(hidden)]
        #[cfg(feature = "postgres")]
        pub fn __rustango_from_aliased_row(
            row: &#root::__rt::sql::sqlx::postgres::PgRow,
            prefix: &str,
        ) -> ::core::result::Result<Self, #root::__rt::sql::sqlx::Error> {
            ::core::result::Result::Ok(Self {
                #( #from_aliased_row_inits ),*
            })
        }
    };
    // v0.23.0-batch8 — MySQL counterpart, gated through the
    // cfg-aware macro_rules so PG-only builds expand to nothing.
    let from_aliased_row_inits_my = &fields.from_aliased_row_inits_my;
    let aliased_row_helper_my = quote! {
        #root::__rt::__impl_my_aliased_row_decoder!(#struct_name, |row, prefix| {
            #( #from_aliased_row_inits_my ),*
        });
    };

    // v0.27 Phase 3 — SQLite counterpart, same hygiene-aware closure
    // pattern + cfg gate on the `sqlite` feature.
    let aliased_row_helper_sqlite = quote! {
        #root::__rt::__impl_sqlite_aliased_row_decoder!(#struct_name, |row, prefix| {
            #( #from_aliased_row_inits ),*
        });
    };

    let load_related_impl = load_related_impl_tokens(struct_name, &fields.fk_relations);
    let load_related_impl_my = load_related_impl_my_tokens(struct_name, &fields.fk_relations);
    let load_related_impl_sqlite =
        load_related_impl_sqlite_tokens(struct_name, &fields.fk_relations);

    // Issue #289 / T2.6 — `#[rustango(manager_fn = "active")]` emits
    // extra `Self::<name>() -> QuerySet<Self>` accessors next to the
    // default `Self::objects()`. Each accessor returns a fresh
    // QuerySet that resolves any `impl <FooManagerExt> for QuerySet<Foo>`
    // methods the user defined.
    let extra_manager_fns: Vec<TokenStream2> = manager_fns
        .iter()
        .map(|fn_ident| {
            let model_name_str = struct_name.to_string();
            let fn_name_str = fn_ident.to_string();
            let doc = format!(
                "Custom-named QuerySet accessor for [`{model_name_str}`]. \
                 Generated by `#[rustango(manager_fn = \"{fn_name_str}\")]` — \
                 equivalent to `Self::objects()`. Chains with any \
                 `impl ... for QuerySet<{model_name_str}> {{ ... }}` \
                 extension methods."
            );
            quote! {
                #[doc = #doc]
                #[must_use]
                pub fn #fn_ident() -> #root::__rt::query::QuerySet<#struct_name> {
                    #root::__rt::query::QuerySet::new()
                }
            }
        })
        .collect();

    quote! {
        impl #struct_name {
            /// Start a new `QuerySet` over this model.
            #[must_use]
            pub fn objects() -> #root::__rt::query::QuerySet<#struct_name> {
                #root::__rt::query::QuerySet::new()
            }

            /// Eloquent-shape alias of [`Self::objects`]. Returns
            /// a fresh `QuerySet<Self>` ready for `.filter()` /
            /// `.where_()` / etc. Matches Laravel muscle-memory:
            ///
            /// ```ignore
            /// // Eloquent:    Post::query()->where('published', true)
            /// // rustango:    Post::query().filter("published", true)
            /// //         or:  Post::objects().filter("published", true)
            /// ```
            ///
            /// Both names point at the same underlying constructor;
            /// neither is preferred.
            #[must_use]
            pub fn query() -> #root::__rt::query::QuerySet<#struct_name> {
                #root::__rt::query::QuerySet::new()
            }

            #( #extra_manager_fns )*

            #insert_method

            #bulk_insert_method

            #bulk_upsert_pool_method

            #bulk_update_method

            #save_method

            #pk_methods

            #pk_value_helper

            #aliased_row_helper

            #column_consts
        }

        #aliased_row_helper_my

        #aliased_row_helper_sqlite

        #load_related_impl

        #load_related_impl_my

        #load_related_impl_sqlite

        #has_pk_value_impl

        #fk_pk_access_impl

        #assign_auto_pk_pool_impl
    }
}

/// Emit `pub const id: …Id = …Id;` per field, inside the inherent impl.
pub(crate) fn column_const_tokens(
    module_ident: &syn::Ident,
    entries: &[ColumnEntry],
) -> TokenStream2 {
    let lines = entries.iter().map(|e| {
        let ident = &e.ident;
        let col_ty = column_type_ident(ident);
        // Documented so apps with `#![deny(missing_docs)]` build.
        let doc = format!("Typed column for the `{}` field.", e.name);
        quote! {
            #[doc = #doc]
            #[allow(non_upper_case_globals)]
            pub const #ident: #module_ident::#col_ty = #module_ident::#col_ty;
        }
    });
    quote! { #(#lines)* }
}

/// Emit a hidden per-model module carrying one zero-sized type per field,
/// each with a `Column` impl pointing back at the model.
pub(crate) fn column_module_tokens(
    module_ident: &syn::Ident,
    struct_name: &syn::Ident,
    entries: &[ColumnEntry],
) -> TokenStream2 {
    let root = rustango_root();
    let items = entries.iter().map(|e| {
        let col_ty = column_type_ident(&e.ident);
        let value_ty = &e.value_ty;
        let name = &e.name;
        let column = &e.column;
        let field_type_tokens = &e.field_type_tokens;
        quote! {
            #[derive(::core::clone::Clone, ::core::marker::Copy)]
            pub struct #col_ty;

            impl #root::__rt::core::Column for #col_ty {
                type Model = super::#struct_name;
                type Value = #value_ty;
                const NAME: &'static str = #name;
                const COLUMN: &'static str = #column;
                const FIELD_TYPE: #root::__rt::core::FieldType = #field_type_tokens;
            }
        }
    });
    quote! {
        #[doc(hidden)]
        #[allow(non_camel_case_types, non_snake_case)]
        pub mod #module_ident {
            // Re-import the parent scope so field types referencing
            // sibling models (e.g. `ForeignKey<Author>`) resolve
            // inside this submodule. Without this we'd hit
            // `proc_macro_derive_resolution_fallback` warnings.
            #[allow(unused_imports)]
            use super::*;
            #(#items)*
        }
    }
}

pub(crate) fn column_type_ident(field_ident: &syn::Ident) -> syn::Ident {
    let name = ident_name(field_ident);
    syn::Ident::new(&format!("{name}_col"), field_ident.span())
}

/// Refuse an `Unset` `Auto` PK as `RowNotFound`: there is no row to update.
pub(crate) fn require_pk_tokens(
    root: &TokenStream2,
    pk_ident: &syn::Ident,
    pk_is_auto: bool,
) -> TokenStream2 {
    if !pk_is_auto {
        return quote!();
    }
    quote! {
        if matches!(self.#pk_ident, #root::__rt::sql::Auto::Unset) {
            return ::core::result::Result::Err(
                #root::__rt::sql::sqlx::Error::RowNotFound.into(),
            );
        }
    }
}

/// Run `body` (of type `ret`) and put the `auto_now` fields back unless
/// `keep` holds for `_saved`, so a failed or no-row write keeps the old stamp.
pub(crate) fn restore_auto_now_unless(
    idents: &[syn::Ident],
    ret: &TokenStream2,
    keep: &TokenStream2,
    body: &TokenStream2,
) -> TokenStream2 {
    if idents.is_empty() {
        return body.clone();
    }
    let prev: Vec<syn::Ident> = (0..idents.len())
        .map(|i| quote::format_ident!("__rustango_auto_now_prev_{}", i))
        .collect();
    quote! {
        #( let #prev = ::core::clone::Clone::clone(&self.#idents); )*
        let _saved: #ret = async { #body }.await;
        if !(#keep) {
            #( self.#idents = #prev; )*
        }
        _saved
    }
}

pub(crate) fn column_module_ident(struct_name: &syn::Ident) -> syn::Ident {
    syn::Ident::new(
        &format!("__rustango_cols_{struct_name}"),
        struct_name.span(),
    )
}
