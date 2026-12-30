//! Helpers shared across the verb modules, over `cli_args`.

use crate::cli_args::ArgError;
use crate::manage_interactive;
use crate::tenancy::error::TenancyError;

/// A usage mistake, worded by the verb.
pub(super) fn usage_error(message: String) -> TenancyError {
    ArgError::new(message).into()
}

/// A flag value that names no variant, with the flag in front.
pub(super) fn flag_error(flag: &str, e: &crate::core::UnknownVariant) -> TenancyError {
    usage_error(format!("{flag}: {e}"))
}

/// A positional argument, or the answer to a prompt on a terminal.
///
/// Off a terminal a missing one is the usage error `missing`, so scripts never
/// block. It lets the menu offer a verb without knowing its positionals.
pub(super) fn positional_or_ask(
    given: Option<&String>,
    prompt: &str,
    missing: &str,
) -> Result<String, TenancyError> {
    match given {
        Some(v) => Ok(v.clone()),
        None => manage_interactive::ask(prompt)
            .map_err(TenancyError::Io)?
            .ok_or_else(|| usage_error(missing.to_owned())),
    }
}

/// Positional `i`, asked for on a terminal; missing, the verb's usage.
pub(super) fn ask_required(
    parsed: &Parsed,
    i: usize,
    prompt: &str,
    usage: &str,
) -> Result<String, TenancyError> {
    positional_or_ask(parsed.positional(i), prompt, &format!("usage: {usage}"))
}

/// A flag value that must be a number.
pub(super) fn number<T: std::str::FromStr>(
    parsed: &Parsed,
    flag: &str,
) -> Result<Option<T>, TenancyError> {
    let Some(raw) = parsed.value(flag)? else {
        return Ok(None);
    };
    raw.parse()
        .map(Some)
        .map_err(|_| usage_error(format!("{flag} expects a whole number, got `{raw}`")))
}

/// Refuse every argument, for a verb that takes none.
///
/// Silently ignoring them means a typo'd flag (`list-operators -active`) or a
/// misremembered argument runs the bare verb and exits 0.
pub(super) fn no_args(args: &[String], verb: &str) -> Result<(), TenancyError> {
    crate::cli_args::no_args(args, verb).map_err(Into::into)
}

pub(super) use crate::cli_args::take_valued_flag;
pub(super) use crate::manage_interactive::{parse, Parsed, Spec};

/// Exactly `N` positionals and no flag; anything else is the usage.
#[cfg(feature = "mcp")]
pub(super) fn positionals<const N: usize>(
    args: &[String],
    verb: &str,
    usage: &str,
) -> Result<[String; N], TenancyError> {
    let spec = Spec {
        verb,
        usage,
        switches: &[],
        valued: &[],
        max_positionals: N,
    };
    let given = parse(args, &spec)?.into_positionals();
    <[String; N]>::try_from(given).map_err(|_| usage_error(format!("usage: {usage}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: Spec<'static> = Spec {
        verb: "v",
        usage: "v <a> [--on] [--k <x>]",
        switches: &["--on"],
        valued: &["--k"],
        max_positionals: 1,
    };

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parse_takes_flag_values_out_of_the_positionals() {
        let p = parse(&argv(&["--k", "false", "acme", "--on"]), &SPEC).expect("ok");
        assert_eq!(p.positional(0).map(String::as_str), Some("acme"));
        assert!(p.has("--on"));
        assert_eq!(p.value("--k").unwrap(), Some("false"));
    }

    #[test]
    fn a_flag_is_never_taken_as_a_value() {
        for bad in [&["a", "--k", "--on"][..], &["a", "--k"]] {
            assert!(parse(&argv(bad), &SPEC).is_err(), "{bad:?}");
        }
        let p = parse(&argv(&["a", "--k=--on"]), &SPEC).unwrap();
        assert_eq!(p.value("--k").unwrap(), Some("--on"));
        assert!(!p.has("--on"));
    }

    /// A mistyped `--password=…` must not print the password.
    #[test]
    fn an_unknown_flag_is_named_without_its_value() {
        let e = parse(&argv(&["--pasword=hunter22"]), &SPEC).unwrap_err();
        assert!(e.to_string().contains("`--pasword`"), "{e}");
        assert!(!e.to_string().contains("hunter22"), "{e}");
    }

    #[test]
    fn take_valued_flag_leaves_the_rest() {
        let take = |a: &[&str]| take_valued_flag(&argv(a), "--k");
        assert_eq!(
            take(&["x", "--k", "1", "--on"]).unwrap(),
            (Some("1".to_owned()), argv(&["x", "--on"]))
        );
        assert_eq!(take(&["--k=1"]).unwrap(), (Some("1".to_owned()), vec![]));
        // Another flag that only begins the same.
        assert_eq!(take(&["--kk=1"]).unwrap(), (None, argv(&["--kk=1"])));
        for bad in [&["--k"][..], &["--k", "--on"], &["--k=1", "--k", "2"]] {
            assert!(take(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parse_refuses_unknown_flags_extra_positionals_and_help() {
        for bad in [&["--rol"][..], &["a", "b"], &["--help"], &["-x"]] {
            assert!(parse(&argv(bad), &SPEC).is_err(), "{bad:?}");
        }
        assert!(parse(&argv(&["--k", "1", "--k", "2"]), &SPEC)
            .unwrap()
            .value("--k")
            .is_err());
    }
}
