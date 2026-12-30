//! `#[derive(Model)]`.

use crate::model::attrs::container::{parse_container_attrs, ContainerAttrs, IndexAttr};
use crate::model::attrs::field::parse_field_attrs;
use crate::model::fields::{collect_fields, detect_field, CollectedFields, ColumnEntry};
use crate::model::from_row::from_row_impl_tokens;
use crate::model::methods::{inherent_impl_tokens, FROZEN_INHERENT};
use crate::model::relations::{
    generic_fk_accessor_tokens, generic_m2m_accessor_tokens, m2m_accessor_tokens,
    reverse_has_accessor_tokens, reverse_helper_tokens, through_accessor_tokens,
};
use crate::model::schema::{capped_index_name, model_impl_tokens};
use crate::rustango_root;
use crate::util::parse::{field_col_hash, ident_name, replace_self, to_snake_case};
use crate::util::types::DetectedKind;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{spanned::Spanned, Data, DeriveInput, Fields};

pub(crate) mod attrs;
pub(crate) mod fields;
pub(crate) mod from_row;
pub(crate) mod methods;
pub(crate) mod relations;
pub(crate) mod schema;
#[cfg(test)]
mod tests;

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
    check_frozen_names(&collected)?;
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
    let display = container.display.as_ref().map(|(name, _)| name.clone());
    let app_label = container.app.clone();

    // Validate admin field-name lists against declared field names.
    // Note: `list_display` is intentionally NOT validated here. It
    // may also reference inventory-registered computed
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

    // Validate each `default_order` column name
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

    check_known_columns(&container, &collected)?;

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
        // The same default column as `process_field`.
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
    // An unbounded String is LONGTEXT on MySQL, which no key can hold (error 1170).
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
        container.table_schema.as_ref().map(|(s, _)| s.as_str()),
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
                    .is_none_or(|s| s.contains(c.name.as_str()))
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
    let column_module = column_module_tokens(
        &module_ident,
        struct_name,
        &collected.column_entries,
        collected.primary_key.as_ref().map(|(ident, _)| ident),
    );
    let from_row_impl = from_row_impl_tokens(
        struct_name,
        &collected.from_row_inits,
        &collected.from_row_inits_my,
        &collected.from_row_inits_at,
        &collected.from_row_inits_at_my,
        &collected.type_checks_at,
        &collected.type_checks_at_my,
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
                .with_audited_row(<#struct_name as #root::__rt::core::Model>::__rustango_audited_row)
                .with_audited_cascade(<#struct_name as #root::__rt::core::Model>::__rustango_audited_cascade)
            }
        }
    };
    let m2m_accessors = m2m_accessor_tokens(struct_name, &container.m2m);
    let generic_m2m_accessors = generic_m2m_accessor_tokens(struct_name, &container.generic_m2m);
    // `#[rustango(through(...))]` accessors.
    let through_accessors = through_accessor_tokens(struct_name, &container.through_relations);
    // `#[rustango(reverse_has(...))]` static accessors.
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

/// A field named like a frozen inherent method would collide with it.
fn check_frozen_names(collected: &CollectedFields) -> syn::Result<()> {
    for entry in &collected.column_entries {
        let name = ident_name(&entry.ident);
        if FROZEN_INHERENT.contains(&name.as_str()) || name.starts_with("__rustango_") {
            return Err(syn::Error::new(
                entry.ident.span(),
                format!(
                    "field `{name}` takes the name of a generated model method; rename the \
                     field and keep the column with `#[rustango(column = \"{name}\")]`. To \
                     run code on writes, use the model signals in `rustango::orm::signals`"
                ),
            ));
        }
    }
    Ok(())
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
        ("schema", c.table_schema.is_some()),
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

/// An index, `get_latest_by` or relation name that is no column of the model
/// is a compile error; an expression index such as `lower(email)` is not checked.
pub(crate) fn check_known_columns(
    container: &ContainerAttrs,
    collected: &CollectedFields,
) -> syn::Result<()> {
    let is_column = |c: &str| collected.column_entries.iter().any(|e| e.column == c);
    // Only plain names: an expression index such as `lower(email)` is legal.
    let plain = |c: &str| c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    let mut found: Vec<(proc_macro2::Span, String)> = Vec::new();
    for idx in &container.indexes {
        for col in idx.columns.iter().filter(|c| plain(c) && !is_column(c)) {
            found.push((
                idx.span,
                format!("index column `{col}` is not a column of this model; its DDL will fail"),
            ));
        }
    }
    let of_relations = container
        .generic_fks
        .iter()
        .flat_map(|g| {
            let columns = [&g.ct_column, &g.pk_column];
            columns.map(|c| (g.span, "generic_fk", c))
        })
        .chain(
            container
                .composite_fks
                .iter()
                .flat_map(|f| f.from.iter().map(|c| (f.span, "fk_composite", c))),
        );
    for (span, attr, col) in of_relations.filter(|(_, _, c)| !is_column(c)) {
        found.push((
            span,
            format!("`{attr}`: `{col}` is not a column of this model"),
        ));
    }
    if let Some((col, _, span)) = &container.get_latest_by {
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
/// each with a `Column` impl pointing back at the model, plus the
/// `__FieldCol` / `__PkKey` impls `ForeignKey`'s `On` resolves through
/// (key and unique fields only).
pub(crate) fn column_module_tokens(
    module_ident: &syn::Ident,
    struct_name: &syn::Ident,
    entries: &[ColumnEntry],
    pk: Option<&syn::Ident>,
) -> TokenStream2 {
    let root = rustango_root();
    let items = entries.iter().map(|e| {
        let col_ty = column_type_ident(&e.ident);
        // Inside the module `Self` would be the column type.
        let value_ty = {
            let ty = &e.value_ty;
            replace_self(quote!(#ty), struct_name)
        };
        let ident = &e.ident;
        let name = &e.name;
        let column = &e.column;
        let field_type_tokens = &e.field_type_tokens;
        let get = e.fk_target.then(|| {
            quote! {
                impl #root::__rt::core::__ColumnGet for #col_ty {
                    fn __get(model: &super::#struct_name) -> &#value_ty {
                        &model.#ident
                    }
                }
            }
        });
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

            #get
        }
    });
    // Only a key or unique field can be a FK target, and only those are
    // readable through `FkTarget`.
    let field_cols = entries.iter().filter(|e| e.fk_target).map(|e| {
        let col_ty = column_type_ident(&e.ident);
        let hash = field_col_hash(&e.name);
        quote! {
            impl #root::__rt::core::__FieldCol<#hash> for #struct_name {
                type Col = #module_ident::#col_ty;
            }
        }
    });
    let pk_key = pk.map(|pk| {
        let col_ty = column_type_ident(pk);
        quote! {
            impl #root::__rt::core::__PkKey for #struct_name {
                type Col = #module_ident::#col_ty;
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
        #(#field_cols)*
        #pk_key
    }
}

pub(crate) fn column_type_ident(field_ident: &syn::Ident) -> syn::Ident {
    let name = ident_name(field_ident);
    syn::Ident::new(&format!("{name}_col"), field_ident.span())
}

pub(crate) fn column_module_ident(struct_name: &syn::Ident) -> syn::Ident {
    syn::Ident::new(
        &format!("__rustango_cols_{struct_name}"),
        struct_name.span(),
    )
}
