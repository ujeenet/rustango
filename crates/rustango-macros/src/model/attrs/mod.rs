//! `#[rustango(...)]` / `#[rgo(...)]` attribute parsing.

pub(crate) mod container;
pub(crate) mod field;
pub(crate) mod ordering;

/// The value of an index's `method = "..."`.
fn index_method(s: &syn::LitStr) -> syn::Result<String> {
    const KNOWN: [&str; 7] = ["btree", "gin", "gist", "brin", "spgist", "hash", "bloom"];
    let method = s.value();
    if KNOWN.contains(&method.as_str()) {
        return Ok(method);
    }
    Err(syn::Error::new(
        s.span(),
        format!(
            "unknown index method `{method}` (supported: {})",
            KNOWN.join(", ")
        ),
    ))
}

/// The trimmed value of `outer(key = "...")`, which may not be empty.
fn non_empty_str(
    inner: &syn::meta::ParseNestedMeta<'_>,
    outer: &str,
    key: &str,
) -> syn::Result<(String, proc_macro2::Span)> {
    let s: syn::LitStr = inner.value()?.parse()?;
    let value = s.value().trim().to_owned();
    if value.is_empty() {
        return Err(syn::Error::new(
            s.span(),
            format!("`{outer}({key} = \"...\")` must not be empty"),
        ));
    }
    Ok((value, s.span()))
}

/// [`non_empty_str`] naming a type in scope; `syn::Ident::new` would panic on
/// a path or a word that is no name.
fn type_ident(
    inner: &syn::meta::ParseNestedMeta<'_>,
    outer: &str,
    key: &str,
) -> syn::Result<syn::Ident> {
    let (name, span) = non_empty_str(inner, outer, key)?;
    syn::parse_str::<syn::Ident>(&name)
        .map(|ident| syn::Ident::new(&ident.to_string(), span))
        .map_err(|_| {
            syn::Error::new(
                span,
                format!("`{outer}({key} = \"{name}\")` is not the name of a type in scope"),
            )
        })
}

#[cfg(test)]
mod tests {
    use proc_macro2::TokenStream;
    use quote::quote;

    /// What the derive says to a model with `attr` on it.
    fn refusal(attr: TokenStream) -> String {
        let model = syn::parse2(quote! {
            #[rustango(table = "t", #attr)]
            struct T {
                #[rustango(primary_key)]
                id: i64,
                content_type_id: i64,
                object_pk: i64,
            }
        });
        let model = model.expect("a struct");
        match crate::expand(&model) {
            Ok(_) => "accepted".to_owned(),
            Err(e) => e.to_compile_error().to_string(),
        }
    }

    #[test]
    fn a_bad_index_is_refused_in_every_form() {
        for attr in [
            quote!(index_when(
                columns = "id",
                condition = "id > 1",
                method = "GIN"
            )),
            quote!(index("id", method = "gni")),
        ] {
            let said = refusal(attr.clone());
            assert!(said.contains("unknown index method"), "{attr}: {said}");
        }
        assert!(refusal(quote!(index = "")).contains("names no column"));
        let fine = quote!(index_when(
            columns = "id",
            condition = "id > 1",
            method = "gin"
        ));
        assert_eq!(refusal(fine), "accepted");
    }

    #[test]
    fn a_relation_on_an_unknown_column_is_refused() {
        let gfk = |ct: &str, pk: &str| {
            refusal(quote!(generic_fk(name = "target", ct_column = #ct, pk_column = #pk)))
        };
        assert!(gfk("content_type", "object_pk").contains("`content_type` is not a column"));
        assert!(gfk("content_type_id", "object").contains("`object` is not a column"));
        assert_eq!(gfk("content_type_id", "object_pk"), "accepted");
    }

    /// A path is told so; it made the derive panic.
    #[test]
    fn a_relation_to_a_path_is_refused() {
        let to = |child: &str| {
            refusal(quote!(reverse_has(name = "kids", child = #child, child_fk_column = "t_id")))
        };
        assert!(to("blog::Kid").contains("not the name of a type"));
        assert!(to(" ").contains("must not be empty"));
        assert_eq!(to(" Kid "), "accepted");
    }
}
