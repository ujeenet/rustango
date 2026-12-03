//! FK, M2M, reverse and generic relation accessors emitted for a model.

use crate::model::attrs::container::{
    GenericFkAttr, GenericM2MAttr, M2MAttr, ReverseHasAttr, ThroughAttr,
};
use crate::model::fields::{ColumnEntry, FkRelation};
use crate::rustango_root;
use crate::util::parse::{ident_name, to_snake_case};
use crate::util::types::DetectedKind;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;

/// Guard before decoding a `select_related` target (#2293): a NULL nullable
/// FK leaves the relation unloaded; a set FK whose row is missing is an error.
pub(crate) fn join_guard_tokens(rel: &FkRelation, receiver: &TokenStream2) -> TokenStream2 {
    let root = rustango_root();
    let parent_ty = &rel.parent_type;
    let field_ident = &rel.field_ident;
    let null_fk = if rel.nullable {
        quote! {
            if #receiver.#field_ident.is_none() {
                return ::core::result::Result::Ok(false);
            }
        }
    } else {
        quote! {}
    };
    quote! {
        #null_fk
        #root::__rt::sql::__rustango_require_join(
            row, <#parent_ty as #root::__rt::core::Model>::SCHEMA, alias,
        )?;
    }
}

/// A target an earlier chain already loaded (`a__b` before `a__c`) is
/// reused, and the deeper chain stitched into it; re-decoding it would
/// drop what that chain loaded.
pub(crate) fn loaded_reuse_tokens(
    rel: &FkRelation,
    receiver: &TokenStream2,
    load: &TokenStream2,
) -> TokenStream2 {
    let root = rustango_root();
    let field_ident = &rel.field_ident;
    let pattern = if rel.nullable {
        quote!(::core::option::Option::Some(#root::__rt::sql::ForeignKey::Loaded { value: __loaded, .. }))
    } else {
        quote!(#root::__rt::sql::ForeignKey::Loaded { value: __loaded, .. })
    };
    quote! {
        if let #pattern = &mut #receiver.#field_ident {
            if let ::core::option::Option::Some(__r) = __rest {
                let _ = #load(&mut **__loaded, row, __r, &__next_alias)?;
            }
            return ::core::result::Result::Ok(true);
        }
    }
}

/// Store the decoded `_parent` on the FK field, keeping the key the row
/// holds: with `on = <unique column>` it is not the parent's PK.
pub(crate) fn loaded_assign_tokens(rel: &FkRelation, receiver: &TokenStream2) -> TokenStream2 {
    let root = rustango_root();
    let field_ident = &rel.field_ident;
    if rel.nullable {
        quote! {
            if let ::core::option::Option::Some(__fk) = &mut #receiver.#field_ident {
                let _pk = ::core::clone::Clone::clone(__fk.pk_ref());
                *__fk = #root::__rt::sql::ForeignKey::loaded(_pk, _parent);
            }
        }
    } else {
        quote! {
            let _pk = ::core::clone::Clone::clone(#receiver.#field_ident.pk_ref());
            #receiver.#field_ident = #root::__rt::sql::ForeignKey::loaded(_pk, _parent);
        }
    }
}

/// Emit `impl LoadRelated for #StructName` — slice 9.0d. Pattern-
/// matches `field_name` against the model's FK fields and, for a
/// match, decodes the FK target via the parent's macro-generated
/// `__rustango_from_aliased_row`, and stores `ForeignKey::Loaded` on
/// `self` under the key the row already holds.
///
/// Always emitted (with empty arms for FK-less models, which
/// return `Ok(false)` for any field name) so the `T: LoadRelated`
/// trait bound on `fetch_on` is universally satisfied — users
/// never have to think about implementing it.
pub(crate) fn load_related_impl_tokens(
    struct_name: &syn::Ident,
    fk_relations: &[FkRelation],
) -> TokenStream2 {
    let root = rustango_root();
    let arms = fk_relations.iter().map(|rel| {
        let parent_ty = &rel.parent_type;
        let field_ident = &rel.field_ident;
        let fk_name = ident_name(field_ident);
        let fk_col = fk_name.as_str();
        let guard = join_guard_tokens(rel, &quote!(self));
        let reuse = loaded_reuse_tokens(
            rel,
            &quote!(self),
            &quote!(#root::__rt::sql::LoadRelated::__rustango_load_related),
        );
        let assign = loaded_assign_tokens(rel, &quote!(self));
        quote! {
            #fk_col => {
                #guard
                #reuse
                let mut _parent: #parent_ty = <#parent_ty>::__rustango_from_aliased_row(row, alias)?;
                // Audit #451 — multi-hop `select_related("a__b__c")`:
                // stitch the deeper relation onto this parent first,
                // decoding it at the accumulated `__next_alias`. The
                // parent type also impls `LoadRelated`, so this recurses
                // the FK chain to arbitrary depth.
                if let ::core::option::Option::Some(__r) = __rest {
                    let _ = #root::__rt::sql::LoadRelated::__rustango_load_related(
                        &mut _parent, row, __r, &__next_alias,
                    )?;
                }
                #assign
                ::core::result::Result::Ok(true)
            }
        }
    });
    quote! {
        #[cfg(feature = "postgres")]
        impl #root::__rt::sql::LoadRelated for #struct_name {
            #[allow(unused_variables)]
            fn __rustango_load_related(
                &mut self,
                row: &#root::__rt::sql::sqlx::postgres::PgRow,
                field_name: &str,
                alias: &str,
            ) -> ::core::result::Result<bool, #root::__rt::sql::sqlx::Error> {
                // Audit #451 — split the multi-hop path: `base` is the FK
                // on THIS model, `__rest` (if any) is the remaining chain
                // to stitch onto the loaded parent. `__next_alias` is the
                // accumulated join alias the parent's columns live under
                // (`{alias}__{next-hop}`), matching `lower_select_related`.
                let (__base, __rest): (&str, ::core::option::Option<&str>) =
                    match field_name.split_once("__") {
                        ::core::option::Option::Some((b, r)) => (b, ::core::option::Option::Some(r)),
                        ::core::option::Option::None => (field_name, ::core::option::Option::None),
                    };
                let __next_alias: ::std::string::String = match __rest {
                    ::core::option::Option::Some(__r) => {
                        let __rb = __r.split_once("__").map(|(b, _)| b).unwrap_or(__r);
                        ::std::format!("{}__{}", alias, __rb)
                    }
                    ::core::option::Option::None => ::std::string::String::new(),
                };
                match __base {
                    #( #arms )*
                    _ => ::core::result::Result::Ok(false),
                }
            }
        }
    }
}

/// MySQL counterpart of [`load_related_impl_tokens`] — v0.23.0-batch8.
/// Emits a call to the cfg-gated `__impl_my_load_related!` `macro_rules`,
/// which expands to a `LoadRelatedMy` impl when rustango is built with
/// the `mysql` feature, and to nothing otherwise. The decoded parent
/// is read via `__rustango_from_aliased_my_row` (the MySQL aliased
/// decoder, also batch8) so the dual emission is symmetric across
/// backends.
pub(crate) fn load_related_impl_my_tokens(
    struct_name: &syn::Ident,
    fk_relations: &[FkRelation],
) -> TokenStream2 {
    let root = rustango_root();
    let arms = fk_relations.iter().map(|rel| {
        let parent_ty = &rel.parent_type;
        let field_ident = &rel.field_ident;
        let fk_name = ident_name(field_ident);
        let fk_col = fk_name.as_str();
        let guard = join_guard_tokens(rel, &quote!(__self));
        let reuse = loaded_reuse_tokens(
            rel,
            &quote!(__self),
            &quote!(#root::__rt::sql::LoadRelatedMy::__rustango_load_related_my),
        );
        let assign = loaded_assign_tokens(rel, &quote!(__self));
        // `self` IS hygiene-tracked through macro_rules — emitted from
        // a different context than the `&mut self` parameter inside
        // the macro_rules-expanded fn. Pass it through as `__self`
        // and let the macro_rules rebind it to the receiver.
        quote! {
            #fk_col => {
                #guard
                #reuse
                let mut _parent: #parent_ty =
                    <#parent_ty>::__rustango_from_aliased_my_row(row, alias)?;
                // Audit #451 — multi-hop: stitch the deeper relation onto
                // the parent at the accumulated alias (see PG twin).
                if let ::core::option::Option::Some(__r) = __rest {
                    let _ = #root::__rt::sql::LoadRelatedMy::__rustango_load_related_my(
                        &mut _parent, row, __r, &__next_alias,
                    )?;
                }
                #assign
                ::core::result::Result::Ok(true)
            }
        }
    });
    quote! {
        #root::__rt::__impl_my_load_related!(#struct_name, |__self, row, field_name, alias, __rest, __next_alias| {
            #( #arms )*
        });
    }
}

/// Same shape as [`load_related_impl_my_tokens`] but for SQLite.
/// Emits a call to `__impl_sqlite_load_related!` which expands to a
/// `LoadRelatedSqlite` impl when the `sqlite` feature is on.
pub(crate) fn load_related_impl_sqlite_tokens(
    struct_name: &syn::Ident,
    fk_relations: &[FkRelation],
) -> TokenStream2 {
    let root = rustango_root();
    let arms = fk_relations.iter().map(|rel| {
        let parent_ty = &rel.parent_type;
        let field_ident = &rel.field_ident;
        let fk_name = ident_name(field_ident);
        let fk_col = fk_name.as_str();
        let guard = join_guard_tokens(rel, &quote!(__self));
        let reuse = loaded_reuse_tokens(
            rel,
            &quote!(__self),
            &quote!(#root::__rt::sql::LoadRelatedSqlite::__rustango_load_related_sqlite),
        );
        let assign = loaded_assign_tokens(rel, &quote!(__self));
        quote! {
            #fk_col => {
                #guard
                #reuse
                let mut _parent: #parent_ty =
                    <#parent_ty>::__rustango_from_aliased_sqlite_row(row, alias)?;
                // Audit #451 — multi-hop: stitch the deeper relation onto
                // the parent at the accumulated alias (see PG twin).
                if let ::core::option::Option::Some(__r) = __rest {
                    let _ = #root::__rt::sql::LoadRelatedSqlite::__rustango_load_related_sqlite(
                        &mut _parent, row, __r, &__next_alias,
                    )?;
                }
                #assign
                ::core::result::Result::Ok(true)
            }
        }
    });
    quote! {
        #root::__rt::__impl_sqlite_load_related!(#struct_name, |__self, row, field_name, alias, __rest, __next_alias| {
            #( #arms )*
        });
    }
}

/// Emit `impl FkPkAccess for #StructName` — slice 9.0e. Pattern-
/// matches `field_name` against the model's FK fields and returns
/// the FK's stored PK as `i64`. Used by `fetch_with_prefetch` to
/// group children by parent PK.
///
/// Always emitted (with `_ => None` for FK-less models) so the
/// trait bound on `fetch_with_prefetch` is universally satisfied.
pub(crate) fn fk_pk_access_impl_tokens(
    struct_name: &syn::Ident,
    fk_relations: &[FkRelation],
) -> TokenStream2 {
    let root = rustango_root();
    let arms = fk_relations.iter().map(|rel| {
        let field_ident = &rel.field_ident;
        let fk_name = ident_name(field_ident);
        let fk_col = fk_name.as_str();
        if rel.pk_kind == DetectedKind::I64 {
            // i64 FK — return the stored PK so prefetch_related can
            // group children by it. Nullable variant unwraps via
            // `as_ref().map(...)`: an unset (NULL) FK column yields
            // `None` and that child sits out of the grouping (correct
            // semantics — it has no parent to attach to).
            if rel.nullable {
                quote! {
                    #fk_col => self.#field_ident
                        .as_ref()
                        .map(|fk| #root::__rt::sql::ForeignKey::pk(fk)),
                }
            } else {
                quote! {
                    #fk_col => ::core::option::Option::Some(self.#field_ident.pk()),
                }
            }
        } else {
            // Non-i64 FK PKs (e.g. `ForeignKey<T, String>`,
            // `ForeignKey<T, Uuid>`) opt out of `prefetch_related`'s
            // i64-keyed grouping path — the trait signature is
            // `Option<i64>` and a non-i64 PK can't lower into it.
            // The FK still works for everything else (CRUD, lazy
            // load via `.get()`, select_related JOINs); only the
            // bulk prefetch grouper needs the integer key.
            quote! {
                #fk_col => ::core::option::Option::None,
            }
        }
    });
    // PK-type-agnostic version: every FK arm emits an
    // `Option<SqlValue>` so `fetch_with_prefetch` can group by any
    // PK type (i64, i32, String, Uuid). Models with non-i64 FK PKs
    // opt OUT of the legacy i64 method (it returns None) but opt IN
    // here.
    let value_arms = fk_relations.iter().map(|rel| {
        let field_ident = &rel.field_ident;
        let fk_name = ident_name(field_ident);
        let fk_col = fk_name.as_str();
        if rel.nullable {
            quote! {
                #fk_col => self.#field_ident
                    .as_ref()
                    .map(|fk| ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        #root::__rt::sql::ForeignKey::pk(fk)
                    )),
            }
        } else {
            quote! {
                #fk_col => ::core::option::Option::Some(
                    ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                        self.#field_ident.pk()
                    )
                ),
            }
        }
    });
    quote! {
        impl #root::__rt::sql::FkPkAccess for #struct_name {
            #[allow(unused_variables)]
            fn __rustango_fk_pk(&self, field_name: &str) -> ::core::option::Option<i64> {
                match field_name {
                    #( #arms )*
                    _ => ::core::option::Option::None,
                }
            }
            #[allow(unused_variables)]
            fn __rustango_fk_pk_value(
                &self,
                field_name: &str,
            ) -> ::core::option::Option<#root::__rt::core::SqlValue> {
                match field_name {
                    #( #value_arms )*
                    _ => ::core::option::Option::None,
                }
            }
        }
    }
}

/// `related_name = "+"`: the FK gets no reverse accessor on its parent.
pub(crate) const NO_REVERSE_ACCESSOR: &str = "+";

/// For every `ForeignKey<Parent>` field on `Child`, emit
/// `impl Parent { pub async fn <child_table>_set(&self, executor) -> Vec<Child> }`.
/// Reads the column the FK points at (`on`, else the PK) and runs one
/// `SELECT … WHERE <fk_column> = $1`: one round trip, no N+1.
///
/// The accessor takes any `SqlExecutor`.
pub(crate) fn reverse_helper_tokens(
    child_ident: &syn::Ident,
    fk_relations: &[FkRelation],
    default_related_name: Option<&str>,
) -> syn::Result<TokenStream2> {
    let root = rustango_root();
    // `related_name = "+"`: no accessor, so a parent from another crate works.
    let fk_relations: Vec<&FkRelation> = fk_relations
        .iter()
        .filter(|rel| rel.related_name.as_deref() != Some(NO_REVERSE_ACCESSOR))
        .collect();
    if fk_relations.is_empty() {
        return Ok(TokenStream2::new());
    }
    // Method-name resolution per FK (issue #816 + follow-up):
    //   1. Field-level `#[rustango(related_name = "...")]` on the FK
    //      itself — wins over everything else.
    //   2. Container-level `default_related_name = "..."` on the
    //      child. Applies to every FK on this model that didn't
    //      override.
    //   3. Fallback: `<child_snake>_set`. `Post` → `post_set`,
    //      `BlogComment` → `blog_comment_set`. Avoids English-plural
    //      edge cases.
    //
    // The PG-on-executor variant keeps the resolved name; the
    // tri-dialect `_pool` variant appends `_pool` to it (matches the
    // framework's convention for the `&Pool` flavor of every helper).
    let default_pg_suffix = default_related_name
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}_set", to_snake_case(&ident_name(child_ident))));
    let name_of = |rel: &FkRelation| {
        rel.related_name
            .clone()
            .unwrap_or_else(|| default_pg_suffix.clone())
    };
    // Two FKs to one parent would define the same method twice (E0592).
    for (i, rel) in fk_relations.iter().enumerate() {
        let parent_ty = &rel.parent_type;
        let parent = quote!(#parent_ty).to_string();
        let name = name_of(rel);
        if let Some(first) = fk_relations[..i].iter().find(|r| {
            let other = &r.parent_type;
            quote!(#other).to_string() == parent && name_of(r) == name
        }) {
            return Err(syn::Error::new_spanned(
                &rel.field_ident,
                format!(
                    "`{}` and `{}` both point at `{parent}` and would both add `{parent}::{name}`; \
                     give one `#[rustango(related_name = \"...\")]`, or `related_name = \"+\"` for none",
                    first.field_ident, rel.field_ident
                ),
            ));
        }
    }
    let impls = fk_relations.iter().map(|rel| {
        let pg_suffix = name_of(rel);
        let pg_method_ident = syn::Ident::new(&pg_suffix, child_ident.span());
        let parent_ty = &rel.parent_type;
        let fk_name = ident_name(&rel.field_ident);
        let fk_col = fk_name.as_str();
        let doc = format!(
            "Fetch every `{child_ident}` whose `{fk_col}` foreign key points at this row. \
             Single SQL query — `SELECT … FROM <{child_ident} table> WHERE {fk_col} = $1` — \
             generated from the FK declaration on `{child_ident}::{fk_col}`. Composes with \
             further `{child_ident}::objects()` filters via direct queryset use."
        );
        quote! {
            impl #parent_ty {
                #[doc = #doc]
                ///
                /// Runs on any [`#root::sql::SqlExecutor`]: a `&Pool`, a held
                /// `PoolConn`, a `PoolTx` or a Postgres sqlx executor.
                ///
                /// # Errors
                /// Returns [`#root::sql::ExecError`] for SQL-writing
                /// or driver failures.
                pub async fn #pg_method_ident<'_c, _E: #root::__rt::sql::SqlExecutor<'_c>>(
                    &self,
                    _executor: _E,
                ) -> ::core::result::Result<
                    ::std::vec::Vec<#child_ident>,
                    #root::__rt::sql::ExecError,
                > {
                    let _key = #root::__rt::sql::__reverse_fk_key::<Self, #child_ident>(self, #fk_col)?;
                    #root::__rt::query::QuerySet::<#child_ident>::new()
                        .filter_op(#fk_col, #root::__rt::core::Op::Eq, _key)
                        .fetch_on(_executor)
                        .await
                }
            }
        }
    });
    Ok(quote! { #( #impls )* })
}

/// Emit `<name>_m2m(&self) -> M2MManager` inherent methods for every M2M
/// relation declared on the model.
/// Emit `{name}_pool` accessor + `set_{name}_for` setter for every
/// `#[rustango(generic_fk(name, ct_column, pk_column))]` declaration.
///
/// Closes #239 + #240 — `comment.content_object` /
/// `comment.content_object = post` ergonomics on top of the existing
/// `GenericForeignKey { content_type_id, object_pk }` primitive.
///
/// `column_entries` is passed so we can resolve each `ct_column` /
/// `pk_column` SQL name back to its Rust field ident — the macro
/// only sees the column-side strings in the attribute, but the
/// emitted accessor needs to read the actual struct field.
pub(crate) fn generic_fk_accessor_tokens(
    struct_name: &syn::Ident,
    generic_fks: &[GenericFkAttr],
    column_entries: &[ColumnEntry],
) -> TokenStream2 {
    let root = rustango_root();
    if generic_fks.is_empty() {
        return TokenStream2::new();
    }
    let methods = generic_fks.iter().filter_map(|gfk| {
        // Resolve `ct_column` + `pk_column` to the struct's Rust
        // field idents. A typo (column name doesn't match any field)
        // emits no method for that registration — the user will see
        // the compiler reject the SCHEMA literal anyway, so there's
        // a clear error path without us double-reporting.
        let ct_ident = column_entries
            .iter()
            .find(|c| c.column == gfk.ct_column)
            .map(|c| c.ident.clone())?;
        let pk_ident = column_entries
            .iter()
            .find(|c| c.column == gfk.pk_column)
            .map(|c| c.ident.clone())?;

        let accessor_ident =
            syn::Ident::new(&format!("{}_pool", gfk.name), struct_name.span());
        let setter_ident =
            syn::Ident::new(&format!("set_{}_for", gfk.name), struct_name.span());
        let name_literal = gfk.name.as_str();

        Some(quote! {
            #[doc = concat!(
                "Resolve the polymorphic `",
                #name_literal,
                "` relation. Reads `self.",
                stringify!(#ct_ident),
                "` + `self.",
                stringify!(#pk_ident),
                "`, looks up the matching `ContentType`, and fetches the target row as a JSON map.\n\n",
                "Returns `Ok(None)` when the ContentType is stale / unseeded or the target row was deleted. Emitted by `#[rustango(generic_fk(name = \"",
                #name_literal,
                "\", ...))]`."
            )]
            pub async fn #accessor_ident(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<#root::__rt::serde_json::Value>,
                #root::__rt::sql::ExecError,
            > {
                let gfk = #root::__rt::contenttypes::GenericForeignKey::new(
                    self.#ct_ident as i64,
                    self.#pk_ident as i64,
                );
                gfk.get_object(pool).await
            }

            #[doc = concat!(
                "Set the polymorphic `",
                #name_literal,
                "` target. Looks up the `ContentType` for `T` via the cached registry, then assigns both `self.",
                stringify!(#ct_ident),
                "` and `self.",
                stringify!(#pk_ident),
                "`.\n\nFollow with `self.insert(pool)` or `self.update(pool)` to persist. Emitted by `#[rustango(generic_fk(name = \"",
                #name_literal,
                "\", ...))]`."
            )]
            pub async fn #setter_ident<T: #root::__rt::core::Model>(
                &mut self,
                pool: &#root::__rt::sql::Pool,
                target_pk: i64,
            ) -> ::core::result::Result<(), #root::__rt::sql::ExecError> {
                let gfk = #root::__rt::contenttypes::GenericForeignKey::for_target::<T>(
                    pool,
                    target_pk,
                ).await?;
                self.#ct_ident = gfk.content_type_id as _;
                self.#pk_ident = gfk.object_pk as _;
                ::core::result::Result::Ok(())
            }
        })
    });
    quote! {
        impl #struct_name {
            #( #methods )*
        }
    }
}

pub(crate) fn m2m_accessor_tokens(
    struct_name: &syn::Ident,
    m2m_relations: &[M2MAttr],
) -> TokenStream2 {
    let root = rustango_root();
    if m2m_relations.is_empty() {
        return TokenStream2::new();
    }
    let methods = m2m_relations.iter().map(|rel| {
        let method_name = format!("{}_m2m", rel.name);
        let method_ident = syn::Ident::new(&method_name, struct_name.span());
        let through = rel.through.as_str();
        let src_col = rel.src.as_str();
        let dst_col = rel.dst.as_str();
        quote! {
            pub fn #method_ident(&self) -> #root::__rt::sql::M2MManager {
                #root::__rt::sql::M2MManager {
                    src_pk: self.__rustango_pk_value(),
                    through: #through,
                    src_col: #src_col,
                    dst_col: #dst_col,
                }
            }
        }
    });
    quote! {
        impl #struct_name {
            #( #methods )*
        }
    }
}

/// Emit `<name>_m2m(&self) -> GenericM2MManager` inherent methods for
/// every `#[rustango(generic_m2m(...))]` (polymorphic M2M, issue #818).
pub(crate) fn generic_m2m_accessor_tokens(
    struct_name: &syn::Ident,
    relations: &[GenericM2MAttr],
) -> TokenStream2 {
    let root = rustango_root();
    if relations.is_empty() {
        return TokenStream2::new();
    }
    let methods = relations.iter().map(|rel| {
        let method_ident = syn::Ident::new(&format!("{}_m2m", rel.name), struct_name.span());
        let through = rel.through.as_str();
        let pk_col = rel.pk_column.as_str();
        let ct_col = rel.ct_column.as_str();
        let related_col = rel.related_column.as_str();
        quote! {
            pub fn #method_ident(&self) -> #root::__rt::sql::GenericM2MManager {
                #root::__rt::sql::GenericM2MManager {
                    src_pk: self.__rustango_pk_value(),
                    src_schema: <Self as #root::__rt::core::Model>::SCHEMA,
                    through: #through,
                    pk_col: #pk_col,
                    ct_col: #ct_col,
                    dst_col: #related_col,
                }
            }
        }
    });
    // Lets an owner delete find and clear its junction rows.
    let entries = relations.iter().map(|rel| {
        let through = rel.through.as_str();
        let pk_col = rel.pk_column.as_str();
        let ct_col = rel.ct_column.as_str();
        let related_col = rel.related_column.as_str();
        let to = match &rel.to {
            Some(t) => quote!(::core::option::Option::Some(#t)),
            None => quote!(::core::option::Option::None),
        };
        let auto_create = rel.auto_create;
        quote! {
            #root::__rt::core::inventory::submit! {
                #root::__rt::core::GenericM2MEntry::new(
                    <#struct_name as #root::__rt::core::Model>::SCHEMA,
                    #through,
                    #pk_col,
                    #ct_col,
                )
                .related(#related_col, #to)
                .auto_create(#auto_create)
            }
        }
    });
    quote! {
        impl #struct_name {
            #( #methods )*
        }
        #( #entries )*
    }
}

/// Emit `<name>_exists_expr()` + `<name>_not_exists_expr()`
/// associated functions for each `#[rustango(reverse_has(...))]`
/// attribute. Issue #830.
///
/// The two emitted functions return ready-to-use `WhereExpr` nodes
/// that downstream callers drop into
/// `QuerySet::<Self>::where_raw(...)`:
///
/// - `<name>_exists_expr()` → `EXISTS (SELECT 1 FROM <child> WHERE
///   <child_fk_column> = OuterRef("<self_pk_column>"))`. Eloquent
///   `whereHas` parity (without the closure-style sub-predicate
///   refinement — that's a follow-up; users can layer additional
///   predicates by constructing the `SelectQuery` themselves and
///   calling `where_raw(exists(query))` from `crate::core::subquery`).
/// - `<name>_not_exists_expr()` → same but `NOT EXISTS`. Eloquent
///   `whereDoesntHave` parity.
///
/// Tri-dialect: `EXISTS` / `NOT EXISTS` over a correlated subquery
/// is portable across PG / MySQL / SQLite. The writer's scope-stack
/// machinery threads the outer-table reference through automatically
/// (`OuterRef(col)` resolves to `<outer>.<col>` at emit time).
pub(crate) fn reverse_has_accessor_tokens(
    struct_name: &syn::Ident,
    reverse_has_relations: &[ReverseHasAttr],
    columns: &[ColumnEntry],
) -> TokenStream2 {
    let root = rustango_root();
    if reverse_has_relations.is_empty() {
        return TokenStream2::new();
    }
    let methods = reverse_has_relations.iter().map(|rel| {
        let exists_name = format!("{}_exists_expr", rel.name);
        let not_exists_name = format!("{}_not_exists_expr", rel.name);
        let count_name = format!("{}_count", rel.name);
        let fetch_name = format!("{}_fetch", rel.name);
        let first_name = format!("{}_first", rel.name);
        let pluck_name = format!("{}_pluck", rel.name);
        let accessor_name = rel.name.as_str();
        let exists_ident = syn::Ident::new(&exists_name, struct_name.span());
        let not_exists_ident = syn::Ident::new(&not_exists_name, struct_name.span());
        let count_ident = syn::Ident::new(&count_name, struct_name.span());
        let fetch_ident = syn::Ident::new(&fetch_name, struct_name.span());
        let first_ident = syn::Ident::new(&first_name, struct_name.span());
        let pluck_ident = syn::Ident::new(&pluck_name, struct_name.span());
        let accessor_ident = syn::Ident::new(accessor_name, struct_name.span());
        let child = &rel.child;
        let child_fk_column = rel.child_fk_column.as_str();
        let self_pk_column = rel.self_pk_column();
        // The instance helpers filter on the value the EXISTS form joins on.
        let self_value = columns
            .iter()
            .find(|c| c.column == self_pk_column)
            .map_or_else(
                || quote! { self.__rustango_pk_value() },
                |c| {
                    let ident = &c.ident;
                    quote! {
                        ::core::convert::Into::<#root::__rt::core::SqlValue>::into(
                            ::core::clone::Clone::clone(&self.#ident)
                        )
                    }
                },
            );
        let exists_doc = format!(
            "Eloquent `whereHas` analog — yields `EXISTS (SELECT 1 \
             FROM <{child}> WHERE {child_fk_column} = <outer>.{self_pk_column})`. \
             Drop into `QuerySet::<{struct_name}>::where_raw(...)` to \
             filter to {struct_name}s with at least one matching child.",
        );
        let not_exists_doc = format!(
            "Eloquent `whereDoesntHave` analog — yields `NOT EXISTS \
             (SELECT 1 FROM <{child}> WHERE {child_fk_column} = \
             <outer>.{self_pk_column})`. Drop into \
             `QuerySet::<{struct_name}>::where_raw(...)` to filter to \
             {struct_name}s with **no** matching child.",
        );
        let count_doc = format!(
            "Eloquent `$model->{name}->count()` analog — returns \
             the number of `{child}` rows whose `{child_fk_column}` \
             matches this `{struct_name}` instance's `{self_pk_column}`. \
             Issued as `SELECT COUNT(*) FROM <{child}> WHERE \
             {child_fk_column} = <self.{self_pk_column}>`.",
            name = rel.name,
        );
        let accessor_doc = format!(
            "Eloquent `$model->{name}` accessor — returns a \
             `QuerySet<{child}>` filtered to rows whose \
             `{child_fk_column}` matches this `{struct_name}` \
             instance's `{self_pk_column}`. **Chainable**: compose `.filter()` \
             / `.order_by()` / `.limit()` etc. on top, then call \
             `.fetch(&pool)` (the QuerySet trait method) when \
             done. For the simple \"fetch all\" hot path with no \
             further composition, prefer the bare-name \
             `{name}_fetch(&pool)` companion.",
            name = rel.name,
        );
        let fetch_doc = format!(
            "Eloquent `$model->{name}->get()` — bare-name hot-path \
             over `{name}(&self).fetch(&pool)`. Use this when \
             you don't need further `.filter()` / `.order_by()` \
             composition; falls back to the chainable accessor when \
             you do. Avoids the `_pool` suffix on the most common \
             call-site shape.",
            name = rel.name,
        );
        quote! {
            #[doc = #accessor_doc]
            pub fn #accessor_ident(&self) -> #root::__rt::query::QuerySet<#child> {
                #root::__rt::query::QuerySet::<#child>::new()
                    .filter(#child_fk_column, #self_value)
            }

            #[doc = #fetch_doc]
            pub async fn #fetch_ident(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<#child>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                self.#accessor_ident().fetch(pool).await
            }

            /// Eloquent `$model->relation->first()` / `hasOne`
            /// semantics — bare-name shortcut over
            /// `self.<name>().first(&pool)`. Returns `None` when no
            /// child rows match. Useful when the relation is
            /// nominally many-to-one in shape but at most one row is
            /// expected (latest comment, primary tag, etc.).
            pub async fn #first_ident(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<#child>,
                #root::__rt::sql::ExecError,
            > {
                self.#accessor_ident().first(pool).await
            }

            /// Eloquent `$model->relation->pluck($col)` — project a
            /// single column from the child rows into a `Vec<U>`.
            /// Skips the typed `Child` decode, which is cheaper when
            /// you only need one column (e.g. `post.comments_pluck::<String>("body", &pool)`).
            pub async fn #pluck_ident<U>(
                &self,
                col: &'static str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<U>,
                #root::__rt::sql::ExecError,
            >
            where
                U: #root::__rt::sql::FlatScalar,
            {
                self.#accessor_ident()
                    .values_list_flat(col)
                    .fetch::<U>(pool)
                    .await
            }

            #[doc = #exists_doc]
            pub fn #exists_ident() -> #root::__rt::core::WhereExpr {
                use #root::__rt::core::{Expr, Model as _, Op, SelectQuery, WhereExpr};
                let child_schema =
                    <#child as #root::__rt::core::Model>::SCHEMA;
                let inner = SelectQuery::new(child_schema).where_clause(WhereExpr::ExprCompare {
                    lhs: Expr::Column(#child_fk_column),
                    op: Op::Eq,
                    rhs: Expr::OuterRef(#self_pk_column),
                });
                WhereExpr::Exists(::std::boxed::Box::new(inner))
            }

            #[doc = #not_exists_doc]
            pub fn #not_exists_ident() -> #root::__rt::core::WhereExpr {
                use #root::__rt::core::{Expr, Model as _, Op, SelectQuery, WhereExpr};
                let child_schema =
                    <#child as #root::__rt::core::Model>::SCHEMA;
                let inner = SelectQuery::new(child_schema).where_clause(WhereExpr::ExprCompare {
                    lhs: Expr::Column(#child_fk_column),
                    op: Op::Eq,
                    rhs: Expr::OuterRef(#self_pk_column),
                });
                WhereExpr::NotExists(::std::boxed::Box::new(inner))
            }

            #[doc = #count_doc]
            pub async fn #count_ident(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                i64,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::CounterPool as _;
                self.#accessor_ident().count(pool).await
            }
        }
    });
    quote! {
        impl #struct_name {
            #( #methods )*
        }
    }
}

/// Emit `<name>_through(&self) -> QuerySet<Far>` accessors for each
/// `#[rustango(through(...))]` attribute. Issue #817.
///
/// Each accessor builds a correlated subquery via
/// `WhereExpr::InSubquery`: the inner `SelectQuery` reads from the
/// intermediate table, filters on the FK column pointing at this
/// model, and projects the intermediate PK. The outer queryset
/// filters the far model by its FK-to-intermediate column being in
/// that set.
///
/// The returned `QuerySet<Far>` is **chainable** — the subquery
/// lives inside a `where_raw` clause so the user's later
/// `.filter()` / `.order_by()` / `.limit()` compositions don't
/// disturb it.
///
/// Tri-dialect: `IN (subquery)` is portable across PG / MySQL /
/// SQLite — no LATERAL or backend-specific syntax involved.
#[allow(clippy::similar_names)] // `intermediate_*` / `far_*` pairs
pub(crate) fn through_accessor_tokens(
    struct_name: &syn::Ident,
    through_relations: &[ThroughAttr],
) -> TokenStream2 {
    let root = rustango_root();
    if through_relations.is_empty() {
        return TokenStream2::new();
    }
    let methods = through_relations.iter().map(|rel| {
        let method_name = format!("{}_through", rel.name);
        let count_name = format!("{}_through_count", rel.name);
        let fetch_name = format!("{}_through_fetch", rel.name);
        let first_name = format!("{}_through_first", rel.name);
        let pluck_name = format!("{}_through_pluck", rel.name);
        let method_ident = syn::Ident::new(&method_name, struct_name.span());
        let count_ident = syn::Ident::new(&count_name, struct_name.span());
        let fetch_ident = syn::Ident::new(&fetch_name, struct_name.span());
        let first_ident = syn::Ident::new(&first_name, struct_name.span());
        let pluck_ident = syn::Ident::new(&pluck_name, struct_name.span());
        let far = &rel.far;
        let intermediate = &rel.intermediate;
        let far_fk_column = rel.far_fk_column.as_str();
        let intermediate_fk_column = rel.intermediate_fk_column.as_str();
        let intermediate_pk_column = rel.intermediate_pk_column.as_str();
        let doc = format!(
            "Eloquent `hasManyThrough` accessor — returns a \
             `QuerySet<{far}>` whose rows reach this `{struct_name}` \
             instance through the intermediate `{intermediate}` table. \
             Generated SQL shape: \
             `… WHERE {far_fk_column} IN (SELECT \
             {intermediate_pk_column} FROM <{intermediate}> WHERE \
             {intermediate_fk_column} = self.pk)`. Chainable like any \
             other QuerySet — compose `.filter()` / `.order_by()` / \
             `.limit()` etc. on top.",
        );
        let count_doc = format!(
            "Eloquent `$model->{name}->count()` analog for the \
             through-relation — returns the number of `{far}` rows \
             reachable through `{intermediate}`. Equivalent to \
             `self.{name}_through().count(pool)` but spelled \
             as a bare instance method for parity with the \
             `reverse_has` `<name>_count` shape.",
            name = rel.name,
        );
        quote! {
            #[doc = #doc]
            pub fn #method_ident(&self) -> #root::__rt::query::QuerySet<#far> {
                use #root::__rt::core::{Filter, Model as _, Op, SelectQuery, WhereExpr};
                let intermediate_schema =
                    <#intermediate as #root::__rt::core::Model>::SCHEMA;
                let sub = SelectQuery::new(intermediate_schema)
                    .where_clause(WhereExpr::Predicate(Filter::new(
                        #intermediate_fk_column,
                        Op::Eq,
                        self.__rustango_pk_value(),
                    )))
                    .projection(::std::vec![#intermediate_pk_column]);
                #root::__rt::query::QuerySet::<#far>::new().where_raw(
                    WhereExpr::InSubquery {
                        column: #far_fk_column,
                        negated: false,
                        subquery: ::std::boxed::Box::new(sub),
                    },
                )
            }

            #[doc = #count_doc]
            pub async fn #count_ident(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                i64,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::CounterPool as _;
                self.#method_ident().count(pool).await
            }

            /// Eloquent `$model->relation->get()` for the
            /// through-relation — bare-name hot-path over
            /// `self.<name>_through().fetch(&pool)`. Use this
            /// when you don't need further `.filter()` /
            /// `.order_by()` composition; falls back to the
            /// chainable accessor when you do. Avoids the `_pool`
            /// suffix on the most common call-site shape.
            pub async fn #fetch_ident(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<#far>,
                #root::__rt::sql::ExecError,
            > {
                use #root::__rt::sql::FetcherPool as _;
                self.#method_ident().fetch(pool).await
            }

            /// Eloquent `hasOneThrough` analog — bare-name shortcut
            /// over `self.<name>_through().first(&pool)`. Returns
            /// `None` when no far rows are reachable through the
            /// intermediate. Useful when at most one row is
            /// expected (latest comment by country, primary tag,
            /// etc.).
            pub async fn #first_ident(
                &self,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::core::option::Option<#far>,
                #root::__rt::sql::ExecError,
            > {
                self.#method_ident().first(pool).await
            }

            /// Pluck a single column from the far rows into `Vec<U>`
            /// — cheaper than the typed `<Far>` decode when only one
            /// scalar column is needed.
            pub async fn #pluck_ident<U>(
                &self,
                col: &'static str,
                pool: &#root::__rt::sql::Pool,
            ) -> ::core::result::Result<
                ::std::vec::Vec<U>,
                #root::__rt::sql::ExecError,
            >
            where
                U: #root::__rt::sql::FlatScalar,
            {
                self.#method_ident()
                    .values_list_flat(col)
                    .fetch::<U>(pool)
                    .await
            }
        }
    });
    quote! {
        impl #struct_name {
            #( #methods )*
        }
    }
}
