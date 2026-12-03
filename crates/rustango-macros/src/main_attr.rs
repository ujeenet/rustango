//! `#[rustango::main]`: the runtime entry point wrapper.

use crate::rustango_root;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::spanned::Spanned;

#[allow(clippy::needless_pass_by_value)] // mirrors the proc-macro entry signature
pub(crate) fn expand_main(args: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let mut input: syn::ItemFn = syn::parse2(item)?;
    if input.sig.asyncness.is_none() {
        return Err(syn::Error::new(
            input.sig.ident.span(),
            "`#[rustango::main]` must wrap an `async fn`",
        ));
    }

    // v0.31.1 (#4): hand-roll the tokio runtime instead of delegating
    // to `#[tokio::main]`. Tokio's proc-macro internally emits
    // `::tokio::*` paths that resolve against the user crate's deps,
    // so calling it through the rustango re-export still requires the
    // user to add tokio to their own Cargo.toml. Building the
    // runtime ourselves keeps the dep transitive through the
    // `runtime` feature on rustango.
    //
    // `flavor` and `logging`; anything else is a compile error.
    let root = rustango_root();
    let MainArgs {
        flavor,
        logging,
        stack_size,
    } = parse_main_args(&args)?;
    let stack_size = match stack_size {
        Some(n) => quote!(#n),
        None => quote!(#root::__rt::runtime::MAIN_STACK_SIZE),
    };
    let builder_call = match flavor {
        Flavor::CurrentThread => quote! {
            #root::__rt::runtime::tokio::runtime::Builder::new_current_thread()
        },
        // Worker threads run handlers and `tokio::spawn` tasks: same stack.
        Flavor::MultiThread => quote! {
            #root::__rt::runtime::tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(#stack_size)
        },
    };

    // The user's fn becomes an inner `async fn` with its own return type;
    // the outer sync fn runs it on a big-stack thread and reports its exit code.
    let mut inner = input.clone();
    inner.sig.ident = syn::Ident::new("__rustango_main_body", input.sig.ident.span());
    // Lint attributes still apply to the body; the rest stay on the outer fn.
    inner.attrs.retain(|a| {
        ["allow", "expect", "deny", "warn", "forbid"]
            .iter()
            .any(|l| a.path().is_ident(l))
    });
    inner.vis = syn::Visibility::Inherited;
    input.sig.asyncness = None;
    input.sig.output = syn::parse2(quote!(-> ::std::process::ExitCode))?;

    // `logging = false` drops the block entirely, so a later
    // `Cli::with_logging()` is the first installer and its
    // `[logging]` settings actually take effect (#1465).
    let logging_prologue = if logging {
        quote! {
            // `Setup`'s defaults, not a copy of them: filter, format and
            // the `Color::Auto` rule live in one place (#1493).
            // `logging` and this macro share the `runtime` gate.
            // The real `RUST_LOG` still wins over `./.env`'s (#2204).
            let _ = #root::__rt::logging::Setup::new()
                .with_default_env_filter(#root::__rt::runtime::main_default_filter())
                .with_format(#root::__rt::runtime::main_format())
                .install();
        }
    } else {
        quote! {}
    };

    input.block = syn::parse2(quote! {{
        { #logging_prologue }
        #inner
        #root::__rt::runtime::run_on_main_thread(#stack_size, || {
            let __rt = #builder_call
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");
            ::std::process::Termination::report(__rt.block_on(__rustango_main_body()))
        })
    }})?;

    Ok(quote! {
        #input
    })
}

pub(crate) enum Flavor {
    MultiThread,
    CurrentThread,
}

/// What `#[rustango::main]` was asked for.
pub(crate) struct MainArgs {
    flavor: Flavor,
    logging: bool,
    /// Bytes of stack for the main thread; `None` keeps the default.
    stack_size: Option<usize>,
}

/// The smallest `stack_size` `#[rustango::main]` accepts: 64 KiB.
pub(crate) const MIN_STACK_SIZE: usize = 64 * 1024;

pub(crate) const MAIN_ARGS_HELP: &str = "supported: `flavor = \"current_thread\" | \"multi_thread\"`, `logging = true | false`, `stack_size = <bytes>`";

/// Parse `#[rustango::main(...)]`; an unknown or misspelt argument is an error.
pub(crate) fn parse_main_args(args: &TokenStream2) -> syn::Result<MainArgs> {
    use syn::parse::Parser as _;
    let metas = syn::punctuated::Punctuated::<syn::MetaNameValue, syn::Token![,]>::parse_terminated
        .parse2(args.clone())
        .map_err(|e| {
            syn::Error::new(
                e.span(),
                format!("#[rustango::main]: {e}; {MAIN_ARGS_HELP}"),
            )
        })?;
    let mut out = MainArgs {
        flavor: Flavor::MultiThread,
        logging: true,
        stack_size: None,
    };
    for meta in &metas {
        let lit = match &meta.value {
            syn::Expr::Lit(l) => Some(&l.lit),
            _ => None,
        };
        let name = meta.path.get_ident().map(ToString::to_string);
        match (name.as_deref(), lit) {
            (Some("flavor"), Some(syn::Lit::Str(s))) if s.value() == "current_thread" => {
                out.flavor = Flavor::CurrentThread;
            }
            (Some("flavor"), Some(syn::Lit::Str(s))) if s.value() == "multi_thread" => {
                out.flavor = Flavor::MultiThread;
            }
            (Some("logging"), Some(syn::Lit::Bool(b))) => out.logging = b.value,
            (Some("stack_size"), Some(syn::Lit::Int(n))) => {
                let bytes = n.base10_parse::<usize>()?;
                if bytes < MIN_STACK_SIZE {
                    return Err(syn::Error::new(
                        n.span(),
                        format!(
                            "#[rustango::main]: `stack_size` must be at least {MIN_STACK_SIZE} bytes"
                        ),
                    ));
                }
                out.stack_size = Some(bytes);
            }
            _ => {
                return Err(syn::Error::new(
                    meta.span(),
                    format!("#[rustango::main]: unsupported argument; {MAIN_ARGS_HELP}"),
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod main_attr_tests {
    use super::*;

    fn expand(args: &str) -> String {
        let body = quote! { async fn main() { run().await } };
        expand_main(args.parse().unwrap(), body)
            .expect("expansion failed")
            .to_string()
    }

    /// Asserts on the expansion rather than on `parse_main_args`,
    /// because the defect was a subscriber reaching the output, not
    /// an argument being misread (#1465).
    #[test]
    fn logging_false_emits_no_subscriber() {
        let out = expand("logging = false");
        assert!(
            !out.contains("logging :: Setup"),
            "`logging = false` must not install a subscriber:\n{out}",
        );
        assert!(
            out.contains("block_on"),
            "the runtime must still be built:\n{out}",
        );
    }

    #[test]
    fn default_still_installs_a_subscriber() {
        // The control. Without it, an `expand_main` that dropped the
        // prologue unconditionally would pass the test above while
        // leaving every default project with no logging at all.
        let out = expand("");
        assert!(
            out.contains("logging :: Setup"),
            "the default entrypoint must still install one:\n{out}",
        );
        // `./app serve` or `./app --port 8080` must keep logging to stdout:
        // only `Cli`, which knows its verbs, moves logs to stderr.
        assert!(
            !out.contains("args ()"),
            "the entrypoint must not route logs by argv:\n{out}",
        );
    }

    #[test]
    fn logging_false_composes_with_flavor() {
        let out = expand("flavor = \"current_thread\", logging = false");
        assert!(!out.contains("logging :: Setup"), "{out}");
        assert!(out.contains("new_current_thread"), "{out}");
    }

    /// The body runs on the big-stack thread; `stack_size` overrides it.
    #[test]
    fn body_runs_on_a_big_stack_thread() {
        let out = expand("");
        assert!(out.contains("run_on_main_thread"), "{out}");
        assert!(out.contains("MAIN_STACK_SIZE"), "{out}");
        let out = expand("stack_size = 16777216, logging = false");
        assert!(out.contains("16777216usize"), "{out}");
        assert!(!out.contains("MAIN_STACK_SIZE"), "{out}");
        assert!(
            out.contains("thread_stack_size"),
            "workers get it too:\n{out}"
        );
    }

    /// A stack too small to run anything is a compile error.
    #[test]
    fn a_tiny_stack_size_is_refused() {
        let body = quote! { async fn main() {} };
        let err = expand_main("stack_size = 4096".parse().unwrap(), body)
            .expect_err("4 KiB")
            .to_string();
        assert!(err.contains("at least"), "{err}");
    }

    /// Lint attributes reach the inner body fn; others do not.
    #[test]
    fn lint_attributes_reach_the_body() {
        let body = quote! {
            #[allow(unused_variables)]
            #[doc = "entry"]
            async fn main() { let x = 1; }
        };
        let out = expand_main(quote!(), body).unwrap().to_string();
        assert_eq!(out.matches("allow (unused_variables)").count(), 2, "{out}");
        assert_eq!(out.matches("doc = \"entry\"").count(), 1, "{out}");
    }

    #[test]
    fn logging_true_is_the_default_shape() {
        assert!(
            parse_main_args(&"logging = true".parse().unwrap())
                .unwrap()
                .logging
        );
        assert!(
            !parse_main_args(&"logging=false".parse().unwrap())
                .unwrap()
                .logging
        );
    }
}

#[cfg(test)]
mod main_arg_tests {
    use super::*;

    fn expand(args: &str) -> syn::Result<TokenStream2> {
        let body = quote! { async fn main() { run().await } };
        expand_main(args.parse().unwrap(), body)
    }

    /// A typo or unknown key is a compile error, not silently ignored.
    #[test]
    fn unknown_or_misspelt_args_are_errors() {
        for args in [
            "logging = flase",
            "multi_thread",
            "workers = 4",
            r#"flavor = "curent_thread""#,
            "worker_threads = 4",
        ] {
            let err = expand(args).expect_err(args).to_string();
            assert!(err.contains("#[rustango::main]"), "{args}: {err}");
        }
    }

    #[test]
    fn supported_args_expand() {
        for args in [
            "",
            r#"flavor = "current_thread""#,
            r#"flavor = "multi_thread", logging = false"#,
            "logging = true",
        ] {
            assert!(expand(args).is_ok(), "{args}");
        }
    }
}
