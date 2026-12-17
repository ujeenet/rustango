//! `#[derive(ViewSet)]`.

use crate::model::attrs::ordering::{parse_ordering_list, split_field_list};
use crate::rustango_root;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{Data, DeriveInput, Fields, LitStr};

pub(crate) struct ViewSetAttrs {
    model: syn::Path,
    /// `filter_backend = expr`, in order.
    filter_backends: Vec<syn::Expr>,
    fields: Vec<String>,
    filter_fields: Vec<String>,
    search_fields: Vec<String>,
    /// (`field_name`, desc)
    ordering: Vec<(String, bool)>,
    page_size: Option<usize>,
    read_only: bool,
    allow_anonymous: bool,
    /// `accept_forms`: also read urlencoded write bodies.
    accept_forms: bool,
    perms: ViewSetPermsAttrs,
    /// `#[viewset(serializer = SomeSerializer)]` — render list /
    /// retrieve / create responses through this `#[derive(Serializer)]`
    /// type instead of the default field-level projection (requires the
    /// `serializer` feature). Tri-dialect.
    serializer: Option<syn::Path>,
}

#[derive(Default)]
pub(crate) struct ViewSetPermsAttrs {
    list: Vec<String>,
    retrieve: Vec<String>,
    create: Vec<String>,
    update: Vec<String>,
    destroy: Vec<String>,
}

pub(crate) fn expand_viewset(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let root = rustango_root();
    let struct_name = &input.ident;

    // Must be a unit struct or an empty named struct.
    match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Unit | Fields::Named(_) => {}
            Fields::Unnamed(_) => {
                return Err(syn::Error::new_spanned(
                    struct_name,
                    "ViewSet can only be derived on a unit struct or an empty named struct",
                ));
            }
        },
        _ => {
            return Err(syn::Error::new_spanned(
                struct_name,
                "ViewSet can only be derived on a struct",
            ));
        }
    }

    let attrs = parse_viewset_attrs(input)?;
    let model_path = &attrs.model;

    let field_lits = attrs.fields.iter().map(String::as_str);

    let filter_fields_call = if attrs.filter_fields.is_empty() {
        quote!()
    } else {
        let lits = attrs.filter_fields.iter().map(String::as_str);
        quote!(.filter_fields(&[ #(#lits),* ]))
    };

    let search_fields_call = if attrs.search_fields.is_empty() {
        quote!()
    } else {
        let lits = attrs.search_fields.iter().map(String::as_str);
        quote!(.search_fields(&[ #(#lits),* ]))
    };

    let ordering_call = if attrs.ordering.is_empty() {
        quote!()
    } else {
        let pairs = attrs.ordering.iter().map(|(f, desc)| {
            let f = f.as_str();
            quote!((#f, #desc))
        });
        quote!(.ordering(&[ #(#pairs),* ]))
    };

    let filter_backends = &attrs.filter_backends;
    let filter_backend_calls = quote!( #( .filter_backend(#filter_backends) )* );

    let page_size_call = if let Some(n) = attrs.page_size {
        quote!(.page_size(#n))
    } else {
        quote!()
    };

    let read_only_call = if attrs.read_only {
        quote!(.read_only())
    } else {
        quote!()
    };
    let allow_anonymous_call = if attrs.allow_anonymous {
        quote!(.allow_anonymous())
    } else {
        quote!()
    };
    let accept_forms_call = if attrs.accept_forms {
        quote!(.accept_forms())
    } else {
        quote!()
    };

    // `.serializer::<S>()` — reshape responses through a derived
    // serializer. Requires the downstream crate to enable the
    // `serializer` feature (the method is gated on it).
    let serializer_call = if let Some(ref ser) = attrs.serializer {
        quote!(.serializer::<#ser>())
    } else {
        quote!()
    };

    let perms = &attrs.perms;
    let perms_call = if perms.list.is_empty()
        && perms.retrieve.is_empty()
        && perms.create.is_empty()
        && perms.update.is_empty()
        && perms.destroy.is_empty()
    {
        quote!()
    } else {
        let list_lits = perms.list.iter().map(String::as_str);
        let retrieve_lits = perms.retrieve.iter().map(String::as_str);
        let create_lits = perms.create.iter().map(String::as_str);
        let update_lits = perms.update.iter().map(String::as_str);
        let destroy_lits = perms.destroy.iter().map(String::as_str);
        quote! {
            // `ViewSetPerms` is non_exhaustive: a literal would not compile in the user's crate.
            .permissions(
                <#root::__rt::viewset::ViewSetPerms as ::core::default::Default>::default()
                    .with_list(::std::vec![ #(#list_lits.to_owned()),* ])
                    .with_retrieve(::std::vec![ #(#retrieve_lits.to_owned()),* ])
                    .with_create(::std::vec![ #(#create_lits.to_owned()),* ])
                    .with_update(::std::vec![ #(#update_lits.to_owned()),* ])
                    .with_destroy(::std::vec![ #(#destroy_lits.to_owned()),* ])
            )
        }
    };

    Ok(quote! {
        impl #struct_name {
            /// Build an `axum::Router` with the six standard REST endpoints
            /// for this ViewSet, mounted at `prefix`.
            ///
            /// Accepts any backend's pool — a `rustango::sql::PgPool`,
            /// `SqlitePool`, `MySqlPool`, or the [`rustango::sql::Pool`]
            /// enum — because they all `Into<Pool>` (#1273). This is why
            /// the derive no longer names `PgPool`, which would not
            /// exist on a project built without the `postgres` feature.
            pub fn router(
                prefix: &str,
                pool: impl ::core::convert::Into<#root::__rt::sql::Pool>,
            ) -> #root::__rt::axum::Router {
                #root::__rt::viewset::ViewSet::for_model(
                    <#model_path as #root::__rt::core::Model>::SCHEMA,
                    &[ #(#field_lits),* ],
                )
                    #filter_fields_call
                    #filter_backend_calls
                    #search_fields_call
                    #ordering_call
                    #page_size_call
                    #perms_call
                    #read_only_call
                    #allow_anonymous_call
                    #accept_forms_call
                    #serializer_call
                    .router(prefix, pool.into())
            }
        }
    })
}

pub(crate) fn parse_viewset_attrs(input: &DeriveInput) -> syn::Result<ViewSetAttrs> {
    let mut model: Option<syn::Path> = None;
    let mut fields: Option<Vec<String>> = None;
    let mut filter_fields: Vec<String> = Vec::new();
    let mut search_fields: Vec<String> = Vec::new();
    let mut ordering: Vec<(String, bool)> = Vec::new();
    let mut page_size: Option<usize> = None;
    let mut read_only = false;
    let mut allow_anonymous = false;
    let mut accept_forms = false;
    let mut perms = ViewSetPermsAttrs::default();
    let mut serializer: Option<syn::Path> = None;
    let mut filter_backends: Vec<syn::Expr> = Vec::new();

    for attr in &input.attrs {
        if !attr.path().is_ident("viewset") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("model") {
                let path: syn::Path = meta.value()?.parse()?;
                model = Some(path);
                return Ok(());
            }
            if meta.path.is_ident("serializer") {
                let path: syn::Path = meta.value()?.parse()?;
                serializer = Some(path);
                return Ok(());
            }
            if meta.path.is_ident("fields") {
                let s: LitStr = meta.value()?.parse()?;
                fields = Some(split_field_list(&s.value()));
                return Ok(());
            }
            if meta.path.is_ident("filter_backend") {
                filter_backends.push(meta.value()?.parse()?);
                return Ok(());
            }
            if meta.path.is_ident("filter_fields") {
                let s: LitStr = meta.value()?.parse()?;
                filter_fields = split_field_list(&s.value());
                return Ok(());
            }
            if meta.path.is_ident("search_fields") {
                let s: LitStr = meta.value()?.parse()?;
                search_fields = split_field_list(&s.value());
                return Ok(());
            }
            if meta.path.is_ident("ordering") {
                let s: LitStr = meta.value()?.parse()?;
                ordering = parse_ordering_list(&s.value());
                return Ok(());
            }
            if meta.path.is_ident("page_size") {
                let lit: syn::LitInt = meta.value()?.parse()?;
                page_size = Some(lit.base10_parse::<usize>()?);
                return Ok(());
            }
            if meta.path.is_ident("read_only") {
                read_only = true;
                return Ok(());
            }
            if meta.path.is_ident("allow_anonymous") {
                allow_anonymous = true;
                return Ok(());
            }
            if meta.path.is_ident("accept_forms") {
                accept_forms = true;
                return Ok(());
            }
            if meta.path.is_ident("permissions") {
                meta.parse_nested_meta(|inner| {
                    let parse_codenames = |inner: &syn::meta::ParseNestedMeta| -> syn::Result<Vec<String>> {
                        let s: LitStr = inner.value()?.parse()?;
                        Ok(split_field_list(&s.value()))
                    };
                    if inner.path.is_ident("list") {
                        perms.list = parse_codenames(&inner)?;
                    } else if inner.path.is_ident("retrieve") {
                        perms.retrieve = parse_codenames(&inner)?;
                    } else if inner.path.is_ident("create") {
                        perms.create = parse_codenames(&inner)?;
                    } else if inner.path.is_ident("update") {
                        perms.update = parse_codenames(&inner)?;
                    } else if inner.path.is_ident("destroy") {
                        perms.destroy = parse_codenames(&inner)?;
                    } else {
                        return Err(inner.error(
                            "unknown permissions key (supported: list, retrieve, create, update, destroy)",
                        ));
                    }
                    Ok(())
                })?;
                return Ok(());
            }
            Err(meta.error(
                "unknown viewset attribute (supported: model, fields, filter_fields, \
                 filter_backend, search_fields, ordering, page_size, read_only, allow_anonymous, accept_forms, \
                 serializer, \
                 permissions(...))",
            ))
        })?;
    }

    let model = model.ok_or_else(|| {
        syn::Error::new_spanned(&input.ident, "`#[viewset(model = SomeModel)]` is required")
    })?;
    // The field list is the write allow-list, so it is never implied.
    let fields = fields.ok_or_else(|| {
        syn::Error::new_spanned(
            &input.ident,
            "`#[viewset(fields = \"id, title\")]` is required: the fields the API renders and writes",
        )
    })?;

    Ok(ViewSetAttrs {
        model,
        filter_backends,
        fields,
        filter_fields,
        search_fields,
        ordering,
        page_size,
        read_only,
        allow_anonymous,
        accept_forms,
        perms,
        serializer,
    })
}
