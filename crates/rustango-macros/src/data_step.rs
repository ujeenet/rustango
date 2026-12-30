//! `#[rustango::data_step(app = "...", id = "...")]` on an `impl` block with
//! `async fn up` (and optionally `async fn down`): registers the step for
//! engine v2 `data_rust` ops, keyed `(app, id)`, with its source for the
//! code hash.

use proc_macro2::{Delimiter, Punct, Spacing, TokenStream as TokenStream2, TokenTree};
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
    // Left out, the step would silently have no way back.
    if let Some(m) = imp.items.iter().find_map(|i| match i {
        syn::ImplItem::Fn(m) if m.sig.ident == "down" && m.sig.asyncness.is_none() => Some(m),
        _ => None,
    }) {
        return Err(syn::Error::new_spanned(
            &m.sig,
            "a data step's `down` must be `async fn down(ctx, batch)`",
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
/// leave no trace; braces a formatter adds or removes do. Frozen: a change
/// here makes every applied step look changed.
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
            TokenTree::Punct(p) => {
                if let Some(op) = glued(p, tokens.get(i + 1)) {
                    out.push_str(&format!("p:{op}\n"));
                    i += 1;
                } else if !spare_comma(tokens, i) {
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
                if is_punct(inner.last(), ',') && !one_tuple(g.delimiter(), &inner, &tokens[..i]) {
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

/// The operators whose halves also mean something apart: `a && b` and
/// `a & &b`, `a || b` and `a | |b| c`, `a << b` and `a < <b>::C`. No other
/// pair does (`> =` is no code), and `>>` closes generics as `> >` does.
fn glued(p: &Punct, next: Option<&TokenTree>) -> Option<&'static str> {
    let Some(TokenTree::Punct(n)) = next else {
        return None;
    };
    if p.spacing() != Spacing::Joint || n.as_char() != p.as_char() {
        return None;
    }
    match p.as_char() {
        '&' => Some("&&"),
        '|' => Some("||"),
        '<' => Some("<<"),
        _ => None,
    }
}

/// Whether the comma at `i` ends a list no delimiter closes: generics
/// (`, >`), a `where` clause (before `{` or `;`), or a `=> { .. }` match arm.
fn spare_comma(tokens: &[TokenTree], i: usize) -> bool {
    let brace = |t: Option<&TokenTree>| matches!(t, Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace);
    if !is_punct(tokens.get(i), ',') {
        return false;
    }
    let next = tokens.get(i + 1);
    if is_punct(next, '>') {
        return true;
    }
    if brace(next) || is_punct(next, ';') {
        return tokens[..i]
            .iter()
            .rev()
            .take_while(|t| !brace(Some(t)) && !is_punct(Some(t), ';'))
            .any(|t| matches!(t, TokenTree::Ident(w) if w == "where"));
    }
    i >= 3
        && brace(tokens.get(i - 1))
        && is_punct(tokens.get(i - 2), '>')
        && is_punct(tokens.get(i - 3), '=')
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
/// call or parameter list stands `before` it. In doubt it counts.
fn one_tuple(delimiter: Delimiter, inner: &[TokenTree], before: &[TokenTree]) -> bool {
    delimiter == Delimiter::Parenthesis && !takes_arguments(before) && !two_elements(inner)
}

/// Whether a comma before the last one surely separates elements: not one
/// that may stand in generics (`(Map<A, B>,)`) or closure parameters.
fn two_elements(inner: &[TokenTree]) -> bool {
    let between = |i: usize, open: char, close: char| {
        inner[..i].iter().any(|t| is_punct(Some(t), open))
            && inner[i..].iter().any(|t| is_punct(Some(t), close))
    };
    (0..inner.len().saturating_sub(1))
        .any(|i| is_punct(inner.get(i), ',') && !between(i, '<', '>') && !between(i, '|', '|'))
}

/// Whether a `(` after `before` opens arguments or parameters: after a name,
/// a macro's `!`, a call or index, `?`, or the generics of one of them.
fn takes_arguments(before: &[TokenTree]) -> bool {
    const KEYWORDS: [&str; 22] = [
        "as", "async", "break", "const", "dyn", "else", "for", "if", "impl", "in", "let", "match",
        "move", "mut", "ref", "return", "static", "unsafe", "where", "while", "yield", "box",
    ];
    let Some((last, rest)) = before.split_last() else {
        return false;
    };
    // `&'a (T,)`: a lifetime is no name.
    let name = |t: &TokenTree, rest: &[TokenTree]| {
        matches!(t, TokenTree::Ident(i) if !KEYWORDS.contains(&i.to_string().as_str()))
            && !is_punct(rest.last(), '\'')
    };
    match last {
        TokenTree::Ident(_) => name(last, rest),
        TokenTree::Group(g) => g.delimiter() != Delimiter::Brace,
        TokenTree::Punct(p) if p.as_char() == '?' => true,
        TokenTree::Punct(p) if p.as_char() == '!' => rest
            .split_last()
            .is_some_and(|(macro_name, rest)| name(macro_name, rest)),
        TokenTree::Punct(p) if p.as_char() == '>' => {
            let Some(open) = generics_open(before) else {
                return false;
            };
            let head = &before[..open];
            // `f::<T>(..)`, `fn f<T>(..)`, `struct S<T>(..)`; else `a < b > (c,)`.
            let turbofish = is_punct(head.last(), ':');
            let defined = head.len() >= 2
                && matches!(&head[head.len() - 2], TokenTree::Ident(k) if k == "fn" || k == "struct");
            turbofish || defined
        }
        _ => false,
    }
}

/// Where the `<` is that the `>` at the end of `tokens` closes.
fn generics_open(tokens: &[TokenTree]) -> Option<usize> {
    let mut depth = 0;
    for i in (0..tokens.len()).rev() {
        // The `>` of `->` and `=>` closes nothing.
        let arrow = i > 0
            && matches!(&tokens[i - 1], TokenTree::Punct(p)
                if matches!(p.as_char(), '-' | '=') && p.spacing() == Spacing::Joint);
        if is_punct(tokens.get(i), '>') {
            if arrow && depth == 0 {
                return None;
            }
            depth += usize::from(!arrow);
        } else if is_punct(tokens.get(i), '<') {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        } else if is_punct(tokens.get(i), ';') {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(src: &str) -> String {
        fixed_form(src.parse().unwrap())
    }

    /// A `down` that is not async was dropped without a word.
    #[test]
    fn a_down_that_is_not_async_is_refused() {
        let made = |down: &str| {
            let item = format!("impl M {{ async fn up(c: C, b: B) -> R {{ x }} {down} }}");
            expand(
                quote!(app = "a", id = "m_v1"),
                item.parse::<TokenStream2>().unwrap(),
            )
        };
        let e = made("fn down(c: C, b: B) -> R { x }").unwrap_err();
        assert!(e.to_string().contains("async fn down"), "{e}");
        assert!(made("async fn down(c: C, b: B) -> R { x }").is_ok());
        assert!(made("").is_ok());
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
            ("(Map<A, B>,)", "(Map<A, B>)"),
            ("(|a, b| a,)", "(|a, b| a)"),
            ("a && b", "a & &b"),
            ("a || b | c", "a | |b| c"),
            ("a << b > ::c", "a < <b>::c"),
            ("a > (b,)", "a > (b)"),
            ("f::<A>(x) && c > (d,)", "f::<A>(x) && c > (d)"),
            ("fn f() -> (A,) {}", "fn f() -> (A) {}"),
            ("x => (a,), y => b", "x => (a), y => b"),
            ("&'a (T,)", "&'a (T)"),
            ("m![a, { b }]", "m![a { b }]"),
            ("x => { a }", "x => a"),
        ] {
            assert_ne!(form(a), form(b), "{a} | {b}");
        }
    }

    /// Frozen: what a formatter does to long calls, generics and clauses.
    #[test]
    fn golden_trailing_commas() {
        let line = |form: &str| -> String { form.split(' ').map(|t| format!("{t}\n")).collect() };
        for (one_line, multi_line, want) in [
            (
                "f::<T>(a)",
                "f::<\n T,\n>(\n a,\n)",
                "i:f p:: p:: p:< i:T p:> ( i:a )",
            ),
            (
                "f::<Vec<fn() -> T>>(a)",
                "f::<Vec<fn() -> T> >(a,)",
                "i:f p:: p:: p:< i:Vec p:< i:fn ( ) p:- p:> i:T p:> p:> ( i:a )",
            ),
            (
                "fn up<'a>(x: A) where A: B {}",
                "fn up<'a,>(\n x: A,\n)\nwhere\n A: B,\n{\n}",
                "i:fn i:up p:< p:' i:a p:> ( i:x p:: i:A ) i:where i:A p:: i:B { }",
            ),
            (
                "struct S<T>(T) where T: B;",
                "struct S<T>(T,) where T: B,;",
                "i:struct i:S p:< i:T p:> ( i:T ) i:where i:T p:: i:B p:;",
            ),
            (
                "a()?(b) + c.await(d)",
                "a()?(b,) + c.await(d,)",
                "i:a ( ) p:? ( i:b ) p:+ i:c p:. i:await ( i:d )",
            ),
            (
                "match a { b => { c } _ => d }",
                "match a { b => { c }, _ => d, }",
                "i:match i:a { i:b p:= p:> { i:c } i:_ p:= p:> i:d }",
            ),
            ("(a, b)", "(a, b,)", "( i:a p:, i:b )"),
            (
                "vec![(a,), b]",
                "vec![(a,), b,]",
                "i:vec p:! [ ( i:a p:, ) p:, i:b ]",
            ),
        ] {
            assert_eq!(form(one_line), line(want), "{one_line}");
            assert_eq!(form(multi_line), line(want), "{multi_line}");
        }
    }

    /// Frozen: `&&`, `||` and `<<` are one token; `>>` is two.
    #[test]
    fn golden_operators() {
        for (src, want) in [
            ("a && b", "i:a p:&& i:b"),
            ("a & &b", "i:a p:& p:& i:b"),
            ("a && &b", "i:a p:&& p:& i:b"),
            ("a || b", "i:a p:|| i:b"),
            ("a << b >> c", "i:a p:<< i:b p:> p:> i:c"),
            ("a >= b", "i:a p:> p:= i:b"),
        ] {
            let want: String = want.split(' ').map(|t| format!("{t}\n")).collect();
            assert_eq!(form(src), want, "{src}");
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
