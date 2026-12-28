//! The `Model` impl: the static `ModelSchema` and its admin config.

use crate::model::attrs::container::{
    AdminAttrs, CheckAttr, CompositeFkAttr, ExcludeAttr, GenericFkAttr, GenericHasAttr,
    GlobalScopeAttr, IndexAttr, M2MAttr, ReverseHasAttr,
};
use crate::model::fields::optional_str;
use crate::rustango_root;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

/// A derived index name within PG's 63 bytes (MySQL takes 64); a longer one
/// keeps a prefix plus a hash of the whole, so two long names stay distinct.
pub(crate) fn capped_index_name(name: String) -> String {
    const MAX: usize = 63;
    if name.len() <= MAX {
        return name;
    }
    // FNV-1a: stable across builds, unlike `DefaultHasher`.
    let hash = name.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    let mut cut = MAX - 9;
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}_{hash:08x}", &name[..cut])
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)] // one per `ModelSchema` slot
pub(crate) fn model_impl_tokens(
    struct_name: &syn::Ident,
    model_name: &str,
    table: &str,
    table_schema: Option<&str>,
    display: Option<&str>,
    app_label: Option<&str>,
    admin: Option<&AdminAttrs>,
    default_order: &[(String, bool, proc_macro2::Span)],
    field_schemas: &[TokenStream2],
    soft_delete_column: Option<&str>,
    permissions: bool,
    audit_track: Option<&[String]>,
    m2m_relations: &[M2MAttr],
    indexes: &[IndexAttr],
    checks: &[CheckAttr],
    excludes: &[ExcludeAttr],
    composite_fks: &[CompositeFkAttr],
    generic_fks: &[GenericFkAttr],
    scope: Option<&str>,
    access: Option<&str>,
    is_view: bool,
    verbose_name: Option<&str>,
    verbose_name_plural: Option<&str>,
    managed: bool,
    base_manager_name: Option<&str>,
    order_with_respect_to: Option<&str>,
    proxy: bool,
    temporary: bool,
    required_db_features: &[String],
    required_db_vendor: Option<&str>,
    default_related_name: Option<&str>,
    db_table_comment: Option<&str>,
    get_latest_by: Option<(&str, bool)>,
    extra_permissions: &[(String, String)],
    default_permissions: &[String],
    global_scopes: &[GlobalScopeAttr],
    reverse_has_relations: &[ReverseHasAttr],
    generic_has_relations: &[GenericHasAttr],
) -> TokenStream2 {
    let root = rustango_root();
    let display_tokens = if let Some(name) = display {
        quote!(::core::option::Option::Some(#name))
    } else {
        quote!(::core::option::Option::None)
    };
    let app_label_tokens = if let Some(name) = app_label {
        quote!(::core::option::Option::Some(#name))
    } else {
        quote!(::core::option::Option::None)
    };
    let soft_delete_tokens = if let Some(col) = soft_delete_column {
        quote!(::core::option::Option::Some(#col))
    } else {
        quote!(::core::option::Option::None)
    };
    let audit_track_tokens = match audit_track {
        None => quote!(::core::option::Option::None),
        Some(names) => {
            let lits = names.iter().map(String::as_str);
            quote!(::core::option::Option::Some(&[ #(#lits),* ]))
        }
    };
    let admin_tokens = admin_config_tokens(admin);
    // Default `tenant` so single-tenant projects (no `scope` attr
    // anywhere) keep working. Container-attr parser
    // already validated the value is "registry" or "tenant".
    let scope_tokens = match scope.map(str::to_ascii_lowercase).as_deref() {
        Some("registry") => quote!(#root::__rt::core::ModelScope::Registry),
        _ => quote!(#root::__rt::core::ModelScope::Tenant),
    };
    // The container-attr parser already validated the value.
    let access_tokens = match access {
        Some("admin_only") => {
            quote!(::core::option::Option::Some(#root::__rt::core::TableAccess::AdminOnly))
        }
        Some("own_pages") => {
            quote!(::core::option::Option::Some(#root::__rt::core::TableAccess::OwnPages))
        }
        Some("never") => {
            quote!(::core::option::Option::Some(#root::__rt::core::TableAccess::Never))
        }
        Some(_) => quote!(::core::option::Option::Some(#root::__rt::core::TableAccess::Open)),
        None => quote!(::core::option::Option::None),
    };
    let verbose_name_tokens = optional_str(verbose_name);
    let verbose_name_plural_tokens = optional_str(verbose_name_plural);
    let base_manager_name_tokens = optional_str(base_manager_name);
    let order_with_respect_to_tokens = optional_str(order_with_respect_to);
    let required_db_features_lits: Vec<&str> =
        required_db_features.iter().map(String::as_str).collect();
    let required_db_vendor_tokens = optional_str(required_db_vendor);
    let default_related_name_tokens = optional_str(default_related_name);
    let db_table_comment_tokens = optional_str(db_table_comment);
    let table_schema_tokens = optional_str(table_schema);
    let get_latest_by_tokens = match get_latest_by {
        Some((col, desc)) => {
            quote!(::core::option::Option::Some((#col, #desc)))
        }
        None => quote!(::core::option::Option::None),
    };
    let extra_permission_tokens: Vec<_> = extra_permissions
        .iter()
        .map(|(c, l)| quote!((#c, #l)))
        .collect();
    let default_permission_tokens: Vec<_> = default_permissions
        .iter()
        .map(|action| quote!(#action))
        .collect();
    let indexes_tokens = indexes.iter().map(|idx| {
        // When no explicit `name = "..."` was given, derive a stable,
        // collision-free name from the table + columns
        // (`<table>_<col>_<col>_idx`) instead of a shared literal that
        // would clash the moment a model declares two unnamed indexes.
        let derived_name = idx
            .name
            .clone()
            .unwrap_or_else(|| capped_index_name(format!("{table}_{}_idx", idx.columns.join("_"))));
        let name = derived_name.as_str();
        let cols: Vec<&str> = idx.columns.iter().map(String::as_str).collect();
        let unique = idx.unique;
        // Map the parsed method string onto the IndexMethod enum
        // variant — kept at the codegen layer so the IR doesn't
        // carry the string form.
        let method_variant = match idx.method.as_str() {
            "gin" => quote!(#root::__rt::core::IndexMethod::Gin),
            "gist" => quote!(#root::__rt::core::IndexMethod::Gist),
            "brin" => quote!(#root::__rt::core::IndexMethod::Brin),
            "spgist" => quote!(#root::__rt::core::IndexMethod::SpGist),
            "hash" => quote!(#root::__rt::core::IndexMethod::Hash),
            "bloom" => quote!(#root::__rt::core::IndexMethod::Bloom),
            _ => quote!(#root::__rt::core::IndexMethod::BTree),
        };
        let where_clause = match &idx.where_clause {
            Some(s) => quote!(::core::option::Option::Some(#s)),
            None => quote!(::core::option::Option::None),
        };
        let include_lits: Vec<&str> = idx.include.iter().map(String::as_str).collect();
        quote! {{
            let mut i = #root::__rt::core::IndexSchema::new(#name, &[ #(#cols),* ]);
            i.unique = #unique;
            i.method = #method_variant;
            i.where_clause = #where_clause;
            i.include = &[ #(#include_lits),* ];
            i
        }}
    });
    let checks_tokens = checks.iter().map(|c| {
        let name = c.name.as_str();
        let expr = c.expr.as_str();
        quote!(#root::__rt::core::CheckConstraint::new(#name, #expr))
    });
    let excludes_tokens = excludes.iter().map(|e| {
        let name = e.name.as_str();
        let using = e.using.as_str();
        let element_tokens = e.elements.iter().map(|(col, op)| {
            let col_s = col.as_str();
            let op_s = op.as_str();
            quote!((#col_s, #op_s))
        });
        let where_tokens = match e.where_clause.as_deref() {
            Some(w) => quote!(::core::option::Option::Some(#w)),
            None => quote!(::core::option::Option::None),
        };
        quote! {{
            let mut e = #root::__rt::core::ExclusionConstraint::new(
                #name,
                #using,
                &[ #(#element_tokens),* ],
            );
            e.where_clause = #where_tokens;
            e
        }}
    });
    let composite_fk_tokens = composite_fks.iter().map(|rel| {
        let name = rel.name.as_str();
        let to = rel.to.as_str();
        let from_cols: Vec<&str> = rel.from.iter().map(String::as_str).collect();
        let on_cols: Vec<&str> = rel.on.iter().map(String::as_str).collect();
        quote! {
            #root::__rt::core::CompositeFkRelation::new(
                #name,
                #to,
                &[ #(#from_cols),* ],
                &[ #(#on_cols),* ],
            )
        }
    });
    let generic_fk_tokens = generic_fks.iter().map(|rel| {
        let name = rel.name.as_str();
        let ct_col = rel.ct_column.as_str();
        let pk_col = rel.pk_column.as_str();
        quote!(#root::__rt::core::GenericRelation::new(#name, #ct_col, #pk_col))
    });
    // `default_order` slice literal. Empty when
    // no `#[rustango(default_order = "...")]` attribute was supplied.
    let default_order_tokens = default_order.iter().map(|(col, desc, _)| {
        let col_lit = col.as_str();
        quote! { (#col_lit, #desc) }
    });

    // `global_scopes` slice literal. Empty when no
    // `#[rustango(global_scope(...))]` attribute was supplied. The
    // `apply` path is re-emitted verbatim so it resolves in the
    // consumer's scope; the name is stored as a string literal.
    let global_scope_tokens = global_scopes.iter().map(|s| {
        let name = s.name.as_str();
        // The slice sits in a nested `const`, where `Self` does not resolve.
        let mut apply = s.apply.clone();
        if let Some(first) = apply.segments.first_mut() {
            if first.ident == "Self" {
                first.ident = struct_name.clone();
            }
        }
        quote!(#root::__rt::core::GlobalScope::new(#name, #apply))
    });

    let m2m_tokens = m2m_relations.iter().map(|rel| {
        let name = rel.name.as_str();
        let to = rel.to.as_str();
        let through = rel.through.table_tokens();
        let src = rel.src.as_str();
        let dst = rel.dst.as_str();
        let auto_create = rel.auto_create;
        quote! {{
            let mut m = #root::__rt::core::M2MRelation::new(#name, #to, #through, #src, #dst);
            m.auto_create = #auto_create;
            m
        }}
    });
    // Emit `Model::reverse_relations()` override
    // when the model declares `#[rustango(reverse_has(...))]`. Each
    // entry uses `<Child as Model>::SCHEMA.table` so the literal stays
    // a const expression. Models without reverse_has fall through to
    // the trait's empty default — no override emitted.
    let reverse_relations_override = if reverse_has_relations.is_empty() {
        quote!()
    } else {
        let entries = reverse_has_relations.iter().map(|rel| {
            let name = rel.name.as_str();
            let child = &rel.child;
            let child_fk_column = rel.child_fk_column.as_str();
            let self_pk_column = rel.self_pk_column();
            quote! {
                #root::__rt::core::ReverseRelation::new(
                    #name,
                    <#child as #root::__rt::core::Model>::SCHEMA,
                    #child_fk_column,
                    #self_pk_column,
                )
            }
        });
        quote! {
            fn reverse_relations() -> &'static [#root::__rt::core::ReverseRelation] {
                const RELS: &[#root::__rt::core::ReverseRelation] = &[ #(#entries),* ];
                RELS
            }
        }
    };
    // `Model::generic_reverse_relations()` override for
    // `#[rustango(generic_has(...))]` (the reverse generic-FK arm).
    let generic_reverse_relations_override = if generic_has_relations.is_empty() {
        quote!()
    } else {
        let entries = generic_has_relations.iter().map(|rel| {
            let name = rel.name.as_str();
            let child = &rel.child;
            let ct_column = rel.ct_column.as_str();
            let pk_column = rel.pk_column.as_str();
            let self_pk_column = rel.self_pk_column();
            quote! {
                #root::__rt::core::GenericReverseRelation::new(
                    #name,
                    <#child as #root::__rt::core::Model>::SCHEMA,
                    #ct_column,
                    #pk_column,
                    #self_pk_column,
                )
            }
        });
        quote! {
            fn generic_reverse_relations() -> &'static [#root::__rt::core::GenericReverseRelation] {
                const RELS: &[#root::__rt::core::GenericReverseRelation] = &[ #(#entries),* ];
                RELS
            }
        }
    };
    let fields_slice = const_slice(
        &quote!(#root::__rt::core::FieldSchema),
        field_schemas.iter().cloned(),
    );
    let m2m_slice = const_slice(&quote!(#root::__rt::core::M2MRelation), m2m_tokens);
    let indexes_slice = const_slice(&quote!(#root::__rt::core::IndexSchema), indexes_tokens);
    let checks_slice = const_slice(&quote!(#root::__rt::core::CheckConstraint), checks_tokens);
    let excludes_slice = const_slice(
        &quote!(#root::__rt::core::ExclusionConstraint),
        excludes_tokens,
    );
    let composite_fk_slice = const_slice(
        &quote!(#root::__rt::core::CompositeFkRelation),
        composite_fk_tokens,
    );
    let generic_fk_slice = const_slice(
        &quote!(#root::__rt::core::GenericRelation),
        generic_fk_tokens,
    );
    let audited_update_override = if audit_track.is_some() {
        quote! {
            fn __rustango_audited_update() -> ::core::option::Option<#root::__rt::audit::AuditedUpdate> {
                ::core::option::Option::Some(Self::__rustango_update_audited)
            }
            fn __rustango_audited_delete() -> ::core::option::Option<#root::__rt::audit::AuditedDelete> {
                ::core::option::Option::Some(Self::__rustango_delete_audited)
            }
            fn __rustango_audited_create() -> ::core::option::Option<#root::__rt::audit::AuditedCreate> {
                ::core::option::Option::Some(Self::__rustango_create_audited)
            }
            fn __rustango_audited_update_record(
            ) -> ::core::option::Option<#root::__rt::audit::AuditedUpdateRecord> {
                ::core::option::Option::Some(Self::__rustango_update_record_audited)
            }
            fn __rustango_audited_row() -> ::core::option::Option<#root::__rt::audit::AuditedRow> {
                ::core::option::Option::Some(Self::__rustango_row_audited)
            }
            fn __rustango_audited_cascade() -> ::core::option::Option<#root::__rt::audit::AuditedCascade> {
                ::core::option::Option::Some(Self::__rustango_cascade_audited)
            }
        }
    } else {
        quote!()
    };
    let global_scope_slice =
        const_slice(&quote!(#root::__rt::core::GlobalScope), global_scope_tokens);
    let temp_model_impl = if temporary {
        quote!(impl #root::__rt::sql::TempModel for #struct_name {})
    } else {
        quote!()
    };
    quote! {
        impl #root::__rt::core::Model for #struct_name {
            const TABLE: &'static str = #table;
            const SCHEMA: &'static #root::__rt::core::ModelSchema = &{
                #root::__rt::core::ModelSchema::from_parts(#root::__rt::core::ModelSchemaParts {
                    name: #model_name,
                    table: #table,
                    table_schema: #table_schema_tokens,
                    fields: #fields_slice,
                    display: #display_tokens,
                    app_label: #app_label_tokens,
                    admin: #admin_tokens,
                    soft_delete_column: #soft_delete_tokens,
                    permissions: #permissions,
                    audit_track: #audit_track_tokens,
                    m2m: #m2m_slice,
                    indexes: #indexes_slice,
                    check_constraints: #checks_slice,
                    exclusion_constraints: #excludes_slice,
                    composite_relations: #composite_fk_slice,
                    generic_relations: #generic_fk_slice,
                    scope: #scope_tokens,
                    default_order: &[ #(#default_order_tokens),* ],
                    is_view: #is_view,
                    verbose_name: #verbose_name_tokens,
                    verbose_name_plural: #verbose_name_plural_tokens,
                    managed: #managed,
                    base_manager_name: #base_manager_name_tokens,
                    order_with_respect_to: #order_with_respect_to_tokens,
                    proxy: #proxy,
                    required_db_features: &[ #(#required_db_features_lits),* ],
                    required_db_vendor: #required_db_vendor_tokens,
                    default_related_name: #default_related_name_tokens,
                    db_table_comment: #db_table_comment_tokens,
                    get_latest_by: #get_latest_by_tokens,
                    extra_permissions: &[ #(#extra_permission_tokens),* ],
                    default_permissions: &[ #(#default_permission_tokens),* ],
                    global_scopes: #global_scope_slice,
                    access: #access_tokens,
                    temporary: #temporary,
                })
            };

            #reverse_relations_override
            #generic_reverse_relations_override
            #audited_update_override
        }

        const _: () = ::core::assert!(
            #root::__rt::core::str_eq(
                <#struct_name as #root::__rt::core::Model>::TABLE,
                <#struct_name as #root::__rt::core::Model>::SCHEMA.table,
            ),
            "`Model::TABLE` must equal `SCHEMA.table`",
        );

        #temp_model_impl
    }
}

/// Emit the `admin: Option<&'static AdminConfig>` field for the model
/// schema. `None` when the user wrote no `#[rustango(admin(...))]`;
/// otherwise a static reference to a populated `AdminConfig`.
pub(crate) fn admin_config_tokens(admin: Option<&AdminAttrs>) -> TokenStream2 {
    let root = rustango_root();
    let Some(admin) = admin else {
        return quote!(::core::option::Option::None);
    };

    let list_display = admin
        .list_display
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let list_display_lits = list_display.iter().map(String::as_str);

    let search_fields = admin
        .search_fields
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let search_fields_lits = search_fields.iter().map(String::as_str);

    let readonly_fields = admin
        .readonly_fields
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let readonly_fields_lits = readonly_fields.iter().map(String::as_str);

    let list_filter = admin
        .list_filter
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let list_filter_lits = list_filter.iter().map(String::as_str);

    let actions = admin
        .actions
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let actions_lits = actions.iter().map(String::as_str);

    let fieldsets = admin
        .fieldsets
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let fieldset_tokens = const_slice(
        &quote!(#root::__rt::core::Fieldset),
        fieldsets.iter().map(|(title, fields)| {
            let title = title.as_str();
            let field_lits = fields.iter().map(String::as_str);
            quote!(#root::__rt::core::Fieldset::new(#title, &[ #( #field_lits ),* ]))
        }),
    );

    let list_display_links = admin
        .list_display_links
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let list_display_links_lits = list_display_links.iter().map(String::as_str);

    let search_help_text = admin.search_help_text.as_deref().unwrap_or("");
    let actions_on_top = admin.actions_on_top.unwrap_or(true);
    let actions_on_bottom = admin.actions_on_bottom.unwrap_or(false);
    let date_hierarchy = admin.date_hierarchy.as_deref().unwrap_or("");

    let prepopulated = admin
        .prepopulated_fields
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let prepopulated_tokens = const_slice(
        &quote!(#root::__rt::core::PrepopulatedField),
        prepopulated.iter().map(|(target, sources)| {
            let target = target.as_str();
            let source_lits = sources.iter().map(String::as_str);
            quote!(#root::__rt::core::PrepopulatedField::new(#target, &[ #( #source_lits ),* ]))
        }),
    );

    let raw_id_fields = admin
        .raw_id_fields
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let raw_id_fields_lits = raw_id_fields.iter().map(String::as_str);

    let autocomplete_fields = admin
        .autocomplete_fields
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let autocomplete_fields_lits = autocomplete_fields.iter().map(String::as_str);

    // list_select_related accepts "all" | "none" | "field, field, …".
    let list_select_related_tokens = match admin.list_select_related.as_deref() {
        None | Some("all") => quote!(#root::__rt::core::ListSelectRelated::All),
        Some("none") => quote!(#root::__rt::core::ListSelectRelated::None),
        Some(raw) => {
            let names: Vec<&str> = raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            quote!(#root::__rt::core::ListSelectRelated::Only(&[ #( #names ),* ]))
        }
    };

    // formfield_overrides: parse "field:widget,field2:widget2" into
    // a Vec<(String, String)>. Empty / unset → no overrides.
    let formfield_pairs: Vec<(&str, &str)> = admin
        .formfield_overrides
        .as_ref()
        .map(|(v, _)| v.iter().map(|(f, w)| (f.as_str(), w.as_str())).collect())
        .unwrap_or_default();
    let formfield_tokens = formfield_pairs.iter().map(|(field, widget)| {
        let field = *field;
        let widget = *widget;
        quote!((#field, #widget))
    });

    let list_per_page = admin.list_per_page.unwrap_or(0);

    let ordering_pairs = admin
        .ordering
        .as_ref()
        .map(|(v, _)| v.as_slice())
        .unwrap_or(&[]);
    let ordering_tokens = ordering_pairs.iter().map(|(name, desc)| {
        let name = name.as_str();
        let desc = *desc;
        quote!((#name, #desc))
    });

    quote! {
        ::core::option::Option::Some({
            const ADMIN: &#root::__rt::core::AdminConfig = &{
                #root::__rt::core::AdminConfig::from_parts(#root::__rt::core::AdminConfigParts {
                    list_display: &[ #( #list_display_lits ),* ],
                    search_fields: &[ #( #search_fields_lits ),* ],
                    list_per_page: #list_per_page,
                    ordering: &[ #( #ordering_tokens ),* ],
                    readonly_fields: &[ #( #readonly_fields_lits ),* ],
                    list_filter: &[ #( #list_filter_lits ),* ],
                    actions: &[ #( #actions_lits ),* ],
                    fieldsets: #fieldset_tokens,
                    list_display_links: &[ #( #list_display_links_lits ),* ],
                    search_help_text: #search_help_text,
                    actions_on_top: #actions_on_top,
                    actions_on_bottom: #actions_on_bottom,
                    date_hierarchy: #date_hierarchy,
                    prepopulated_fields: #prepopulated_tokens,
                    raw_id_fields: &[ #( #raw_id_fields_lits ),* ],
                    autocomplete_fields: &[ #( #autocomplete_fields_lits ),* ],
                    list_select_related: #list_select_related_tokens,
                    formfield_overrides: &[ #( #formfield_tokens ),* ],
                })
            };
            ADMIN
        })
    }
}

/// A `&'static [ty]` of `const fn` results. The slice needs its own
/// `const`: a `&[..]` assigned in a statement is not extended to `'static`.
pub(crate) fn const_slice(
    ty: &TokenStream2,
    items: impl Iterator<Item = TokenStream2>,
) -> TokenStream2 {
    quote!({
        const ITEMS: &[#ty] = &[ #(#items),* ];
        ITEMS
    })
}
