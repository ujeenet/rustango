//! `#[rustango::data_step(app = "...", id = "...")]` on an `impl` block with
//! `async fn up` (and optionally `async fn down`): registers the step for
//! engine v2 `data_rust` ops, keyed `(app, id)`, with its source for the
//! code hash.

use proc_macro2::{Delimiter, TokenStream as TokenStream2, TokenTree};
use quote::quote;
use syn::parse::Parser as _;

pub(crate) fn expand(args: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let mut app: Option<syn::LitStr> = None;
    let mut id: Option<syn::LitStr> = None;
    let parser = syn::meta::parser(|meta| {
        let lit: syn::LitStr = meta.value()?.parse()?;
        if meta.path.is_ident("app") {
            app = Some(lit);
        } else if meta.path.is_ident("id") {
            id = Some(lit);
        } else {
            return Err(meta.error("expected `app` or `id`"));
        }
        Ok(())
    });
    parser.parse2(args)?;
    let span = proc_macro2::Span::call_site();
    let app = app.ok_or_else(|| syn::Error::new(span, "`data_step` needs `app = \"...\"`"))?;
    let id = id.ok_or_else(|| syn::Error::new(span, "`data_step` needs `id = \"...\"`"))?;
    // The item as written, before `syn`: what the code hash covers (helpers it calls are not).
    let code = fixed_form(item.clone());
    let imp: syn::ItemImpl = syn::parse2(item)?;
    let syn::Type::Path(ty) = &*imp.self_ty else {
        return Err(syn::Error::new_spanned(
            &imp.self_ty,
            "`data_step` goes on `impl Name`",
        ));
    };
    let name = ty
        .path
        .get_ident()
        .ok_or_else(|| syn::Error::new_spanned(ty, "`data_step` goes on `impl Name`"))?
        .clone();
    let has = |f: &str| {
        imp.items.iter().any(
            |i| matches!(i, syn::ImplItem::Fn(m) if m.sig.ident == f && m.sig.asyncness.is_some()),
        )
    };
    if !has("up") {
        return Err(syn::Error::new_spanned(
            &name,
            "a data step needs `async fn up(ctx, batch)`",
        ));
    }
    let root = crate::rustango_root();
    let v2 = quote!(#root::__rt::migrate::v2);
    // What rustango 0.98 and older hashed; its text follows the compiler and the layout.
    let printed = quote!(#imp).to_string();
    let down = if has("down") {
        quote! {{
            fn __rustango_down<'a, 'b>(
                ctx: &'a mut #v2::StepCtx<'b>,
                batch: #v2::Batch,
            ) -> #v2::StepFuture<'a> {
                ::std::boxed::Box::pin(#name::down(ctx, batch))
            }
            ::core::option::Option::Some(__rustango_down as #v2::StepFn)
        }}
    } else {
        quote!(::core::option::Option::None)
    };
    let name_str = name.to_string();
    Ok(quote! {
        #[allow(dead_code)]
        pub struct #name;

        #imp

        const _: () = {
            fn __rustango_up<'a, 'b>(
                ctx: &'a mut #v2::StepCtx<'b>,
                batch: #v2::Batch,
            ) -> #v2::StepFuture<'a> {
                ::std::boxed::Box::pin(#name::up(ctx, batch))
            }
            #root::__rt::inventory::submit! {
                #v2::DataStep {
                    app: #app,
                    id: #id,
                    type_name: ::core::concat!(::core::module_path!(), "::", #name_str),
                    up: __rustango_up,
                    down: #down,
                    code: #code,
                    printed: #printed,
                }
            }
        };
    })
}

/// `tokens` in a form of our own, one token per line, so no compiler or
/// layout moves it. Whitespace, comments, doc comments and trailing commas
/// leave no trace. Frozen: a change here makes every applied step look changed.
fn fixed_form(tokens: TokenStream2) -> String {
    let mut out = String::new();
    write_tokens(&visible(tokens), &mut out);
    out
}

/// The tokens with invisible groups (`macro_rules!` fragments) opened:
/// compilers differ in where they put them.
fn visible(tokens: TokenStream2) -> Vec<TokenTree> {
    let mut out = Vec::new();
    for t in tokens {
        match t {
            TokenTree::Group(g) if g.delimiter() == Delimiter::None => {
                out.extend(visible(g.stream()));
            }
            t => out.push(t),
        }
    }
    out
}

fn write_tokens(tokens: &[TokenTree], out: &mut String) {
    let mut i = 0;
    while let Some(t) = tokens.get(i) {
        if let Some(n) = doc_attribute(&tokens[i..]) {
            i += n;
            continue;
        }
        match t {
            TokenTree::Ident(x) => out.push_str(&format!("i:{x}\n")),
            // No spacing: `>>` and `> >` are one text in different layouts.
            TokenTree::Punct(p) => {
                let trailing = p.as_char() == ',' && is_punct(tokens.get(i + 1), '>');
                if !trailing {
                    out.push_str(&format!("p:{}\n", p.as_char()));
                }
            }
            // The length keeps a literal with a line break apart from tokens.
            TokenTree::Literal(l) => {
                let text = l.to_string();
                out.push_str(&format!("l{}:{text}\n", text.len()));
            }
            TokenTree::Group(g) => {
                let (open, close) = match g.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                let mut inner = visible(g.stream());
                let before = i.checked_sub(1).map(|b| &tokens[b]);
                if is_punct(inner.last(), ',') && !one_tuple(g.delimiter(), &inner, before) {
                    inner.pop();
                }
                out.push_str(&format!("{open}\n"));
                write_tokens(&inner, out);
                out.push_str(&format!("{close}\n"));
            }
        }
        i += 1;
    }
}

fn is_punct(t: Option<&TokenTree>, c: char) -> bool {
    matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c)
}

/// How many tokens the `#[doc …]` or `#![doc …]` at the start of `tokens`
/// takes: compilers differ in how they quote a doc comment.
fn doc_attribute(tokens: &[TokenTree]) -> Option<usize> {
    if !is_punct(tokens.first(), '#') {
        return None;
    }
    let at = 1 + usize::from(is_punct(tokens.get(1), '!'));
    let Some(TokenTree::Group(g)) = tokens.get(at) else {
        return None;
    };
    let doc = g.delimiter() == Delimiter::Bracket
        && matches!(g.stream().into_iter().next(), Some(TokenTree::Ident(i)) if i == "doc");
    doc.then_some(at + 1)
}

/// Whether `(x,)` may be a one-element tuple, where the comma counts: no
/// call or parameter list stands before it. In doubt it counts.
fn one_tuple(delimiter: Delimiter, inner: &[TokenTree], before: Option<&TokenTree>) -> bool {
    const KEYWORDS: [&str; 20] = [
        "as", "break", "const", "dyn", "else", "for", "if", "impl", "in", "let", "match", "move",
        "mut", "ref", "return", "static", "where", "while", "yield", "box",
    ];
    if delimiter != Delimiter::Parenthesis
        || (0..inner.len())
            .filter(|i| is_punct(inner.get(*i), ','))
            .count()
            != 1
    {
        return false;
    }
    let call = match before {
        Some(TokenTree::Ident(i)) => !KEYWORDS.contains(&i.to_string().as_str()),
        Some(TokenTree::Group(g)) => g.delimiter() != Delimiter::Brace,
        Some(TokenTree::Punct(p)) => p.as_char() == '!',
        _ => false,
    };
    !call
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(src: &str) -> String {
        fixed_form(src.parse().unwrap())
    }

    /// Frozen across releases, written out by hand.
    #[test]
    fn golden_fixed_form() {
        let src =
            "impl Move { async fn up(c: &mut Ctx<'_>) -> R { c.raw(r#\"a\"#, -1u8)?; Ok(()) } }";
        let want = "i:impl i:Move { i:async i:fn i:up ( i:c p:: p:& i:mut i:Ctx p:< p:' i:_ p:> ) \
                    p:- p:> i:R { i:c p:. i:raw ( l6:r#\"a\"# p:, p:- l3:1u8 ) p:? p:; i:Ok ( ( ) ) } }";
        let want: String = want.split(' ').map(|t| format!("{t}\n")).collect();
        assert_eq!(form(src), want);
    }

    #[test]
    fn layout_comments_and_trailing_commas_do_not_count() {
        let short = form("impl M { fn up(a: A, b: Vec<Vec<u8>>) -> R<A, B> { f(a, b); g(a) } }");
        let long = form(
            "/// What it does.
             impl M {
                 #![doc = r\"inner\"]
                 // a comment
                 fn up(
                     a: A, /* here */
                     b: Vec< Vec<u8> >,
                 ) -> R<
                     A,
                     B,
                 > {
                     /** a doc */
                     f(
                         a,
                         b,
                     );
                     g(
                         a,
                     )
                 }
             }",
        );
        assert_eq!(short, long);
    }

    #[test]
    fn a_change_of_code_counts() {
        for (a, b) in [
            ("a + b", "a - b"),
            ("f(\"x\")", "f(\"y\")"),
            ("f(\"a b\")", "f(\"a  b\")"),
            ("let x = (a,);", "let x = (a);"),
            ("return (a,)", "return (a)"),
            ("a = 1", "a = 1u8"),
            ("{ a }", "( a )"),
            ("#[cfg(x)] a", "a"),
            ("\"a\\ni:b\"", "\"a\" b"),
        ] {
            assert_ne!(form(a), form(b), "{a} | {b}");
        }
    }

    /// A `macro_rules!` fragment comes in an invisible group.
    #[test]
    fn invisible_groups_do_not_count() {
        let inner: TokenStream2 = "u8".parse().unwrap();
        let group = proc_macro2::Group::new(Delimiter::None, inner);
        assert_eq!(fixed_form(quote!(x: #group)), form("x: u8"));
    }
}
