//! Arguments of an app or crate command, read as the built-in verbs read
//! theirs: an unknown flag is refused, never ignored.

use crate::cli_args::{self, ArgError, Parsed, Spec};

/// What a command accepts. Declare it once, then [`parse`](Self::parse).
///
/// ```
/// use rustango::manage::ArgSpec;
///
/// # fn demo() -> Result<(), rustango::manage::CommandError> {
/// let args = ["alice", "--note=hi", "--dry-run"].map(String::from);
/// let a = ArgSpec::new("reset-link <user> [--note <text>] [--dry-run]")
///     .positionals(1)
///     .option("--note")
///     .switch("--dry-run")
///     .parse(&args)?;
/// assert_eq!(a.required(0)?, "alice");
/// assert_eq!(a.value("--note")?, Some("hi"));
/// assert!(a.has("--dry-run"));
/// # Ok(()) }
/// # demo().unwrap();
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct ArgSpec {
    usage: String,
    switches: Vec<String>,
    valued: Vec<String>,
    positionals: usize,
}

impl ArgSpec {
    /// A command that takes nothing yet. `usage` is what `--help` and a wrong
    /// argument print; it starts with the command's name.
    pub fn new(usage: impl Into<String>) -> Self {
        Self {
            usage: usage.into(),
            switches: Vec::new(),
            valued: Vec::new(),
            positionals: 0,
        }
    }

    /// Accept `flag`, such as `--dry-run`, which takes no value.
    ///
    /// # Panics
    /// When `flag` does not start with `-`: it could never match.
    pub fn switch(mut self, flag: &str) -> Self {
        self.switches.push(flag_name(flag));
        self
    }

    /// Accept `flag` with a value: `--note hi` or `--note=hi`.
    ///
    /// # Panics
    /// As [`switch`](Self::switch).
    pub fn option(mut self, flag: &str) -> Self {
        self.valued.push(flag_name(flag));
        self
    }

    /// Accept up to `max` arguments that are not flags. Default 0.
    pub fn positionals(mut self, max: usize) -> Self {
        self.positionals = max;
        self
    }

    /// Split `args`, the ones the command's handler got.
    ///
    /// # Errors
    /// An unknown flag, a missing value or an extra argument. `--help` and
    /// `-h` are an error too: return it with `?` and the CLI prints the usage
    /// and exits 0.
    pub fn parse(&self, args: &[String]) -> Result<ParsedArgs, ArgError> {
        let switches: Vec<&str> = self.switches.iter().map(String::as_str).collect();
        let valued: Vec<&str> = self.valued.iter().map(String::as_str).collect();
        let parsed = cli_args::parse(
            args,
            &Spec {
                verb: self.usage.split_whitespace().next().unwrap_or_default(),
                usage: &self.usage,
                switches: &switches,
                valued: &valued,
                max_positionals: self.positionals,
            },
        )?;
        Ok(ParsedArgs {
            spec: self.clone(),
            parsed,
        })
    }
}

fn flag_name(flag: &str) -> String {
    assert!(
        flag.starts_with('-'),
        "`{flag}` is not a flag; write `--{flag}`"
    );
    flag.to_owned()
}

/// The arguments [`ArgSpec::parse`] read.
#[derive(Debug)]
pub struct ParsedArgs {
    spec: ArgSpec,
    parsed: Parsed,
}

impl ParsedArgs {
    /// Argument `i` (from 0) that is not a flag.
    #[must_use]
    pub fn positional(&self, i: usize) -> Option<&str> {
        self.parsed.positional(i).map(String::as_str)
    }

    /// [`positional`](Self::positional) `i`, which the command cannot do without.
    ///
    /// # Errors
    /// It is missing; the error is the usage.
    pub fn required(&self, i: usize) -> Result<&str, ArgError> {
        self.positional(i)
            .ok_or_else(|| ArgError::new(format!("usage: {}", self.spec.usage)))
    }

    /// Whether the switch `flag` was given.
    ///
    /// # Panics
    /// When `flag` is not an [`ArgSpec::switch`] of this command, so a typo
    /// in the code does not read as "not given".
    #[must_use]
    pub fn has(&self, flag: &str) -> bool {
        declared(flag, &self.spec.switches, "switch");
        self.parsed.has(flag)
    }

    /// The value of the option `flag`.
    ///
    /// # Errors
    /// It was given twice.
    ///
    /// # Panics
    /// When `flag` is not an [`ArgSpec::option`] of this command.
    pub fn value(&self, flag: &str) -> Result<Option<&str>, ArgError> {
        declared(flag, &self.spec.valued, "option");
        self.parsed.value(flag)
    }

    /// Every value of the option `flag`, in order, for one that can repeat.
    ///
    /// # Panics
    /// As [`value`](Self::value).
    #[must_use]
    pub fn values(&self, flag: &str) -> Vec<&str> {
        declared(flag, &self.spec.valued, "option");
        self.parsed.values(flag)
    }
}

fn declared(flag: &str, known: &[String], kind: &str) {
    assert!(
        known.iter().any(|k| k == flag),
        "`{flag}` is not declared: add `.{kind}(\"{flag}\")` to this command's ArgSpec"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ArgSpec {
        ArgSpec::new("send <to> [--note <text>]... [--dry-run]")
            .positionals(1)
            .option("--note")
            .switch("--dry-run")
    }

    fn parse(v: &[&str]) -> Result<ParsedArgs, ArgError> {
        spec().parse(&v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn a_command_reads_its_arguments() {
        let a = parse(&["--note", "x=1", "bob", "--dry-run"]).unwrap();
        assert_eq!(a.required(0).unwrap(), "bob");
        assert_eq!(a.positional(1), None);
        assert!(a.has("--dry-run"));
        assert_eq!(a.value("--note").unwrap(), Some("x=1"));

        let a = parse(&["--note=a=b", "--note="]).unwrap();
        assert_eq!(a.values("--note"), ["a=b", ""]);
        assert!(!a.has("--dry-run"));
        assert!(a.value("--note").unwrap_err().to_string().contains("twice"));
        let e = a.required(0).unwrap_err();
        assert!(e.to_string().starts_with("usage: send <to>"), "{e}");
        assert!(!e.is_help());
    }

    #[test]
    fn a_wrong_argument_is_refused() {
        for (args, why) in [
            (&["--dry-rnu"][..], "send: unknown flag `--dry-rnu`"),
            (&["--nope=1"], "send: unknown flag `--nope=1`"),
            (&["bob", "eve"], "send does not take `eve`"),
            (&["--note"], "--note requires a value"),
            (&["--note", "--dry-run"], "`--note` needs a value"),
            (&["--dry-run=yes"], "--dry-run takes no value"),
        ] {
            let e = parse(args).unwrap_err();
            assert!(e.to_string().contains(why), "{args:?}: {e}");
            assert!(!e.is_help());
        }
        for flag in ["--help", "-h"] {
            let e = parse(&["bob", flag]).unwrap_err();
            assert!(e.is_help() && e.to_string().starts_with("send <to>"), "{e}");
        }
    }

    #[test]
    #[should_panic(expected = "`--dry` is not declared")]
    fn reading_an_undeclared_switch_panics() {
        let _ = parse(&[]).unwrap().has("--dry");
    }

    #[test]
    #[should_panic(expected = "`--dry-run` is not declared")]
    fn reading_a_switch_as_an_option_panics() {
        let _ = parse(&[]).unwrap().value("--dry-run");
    }
}
