//! `manage` verb arguments: one parser, so every verb refuses an unknown
//! flag the same way.
#![cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]

/// A refused `manage` argument; the message is the whole error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgError {
    message: String,
    help: bool,
}

impl ArgError {
    /// A mistake [`ArgSpec`](crate::manage::ArgSpec) cannot see, such as
    /// `--days` without a number. The CLI prints `message` and exits 65.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            help: false,
        }
    }

    /// What `--help` answers.
    pub(crate) fn help_text(usage: &str) -> Self {
        Self {
            message: usage.to_owned(),
            help: true,
        }
    }

    /// `arg`, which `verb` does not know: `--help`, a flag or an extra word.
    pub(crate) fn unexpected(verb: &str, arg: &str, usage: &str) -> Self {
        match arg {
            "--help" | "-h" => Self::help_text(usage),
            // Cut at `=`: the value of a mistyped `--password=x` is not printed.
            a if a.starts_with('-') => {
                let a = a.split_once('=').map_or(a, |(flag, _)| flag);
                Self::new(format!("{verb}: unknown flag `{a}` — usage: {usage}"))
            }
            a => Self::new(format!("{verb} does not take `{a}` — usage: {usage}")),
        }
    }

    /// `--help` or `-h` was asked for; the message is the usage. From an app
    /// command the CLI prints it and exits 0.
    #[must_use]
    pub fn is_help(&self) -> bool {
        self.help
    }
}

impl std::error::Error for ArgError {}

impl std::fmt::Display for ArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<ArgError> for crate::migrate::MigrateError {
    fn from(e: ArgError) -> Self {
        Self::Usage(e)
    }
}

/// What a verb accepts. Declared once so every verb refuses the same way:
/// an ignored flag runs the bare verb and exits 0.
pub(crate) struct Spec<'a> {
    pub(crate) verb: &'a str,
    pub(crate) usage: &'a str,
    /// Flags without a value (`--dry-run`).
    pub(crate) switches: &'a [&'a str],
    /// Flags that consume the next argument (`--password <p>`).
    pub(crate) valued: &'a [&'a str],
    pub(crate) max_positionals: usize,
}

/// Arguments split by [`parse`]: flag values are never positionals.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    positionals: Vec<String>,
    switches: Vec<String>,
    values: Vec<(String, String)>,
}

impl Parsed {
    #[cfg(feature = "tenancy")]
    pub(crate) fn into_positionals(self) -> Vec<String> {
        self.positionals
    }

    pub(crate) fn positional(&self, i: usize) -> Option<&String> {
        self.positionals.get(i)
    }

    /// Positional `i`, or the usage as the error.
    pub(crate) fn required(&self, i: usize, usage: &str) -> Result<String, ArgError> {
        self.positional(i)
            .cloned()
            .ok_or_else(|| ArgError::new(format!("usage: {usage}")))
    }

    pub(crate) fn has(&self, flag: &str) -> bool {
        self.switches.iter().any(|s| s == flag)
    }

    /// `--on` / `--off`, refusing both rather than guessing.
    pub(crate) fn on_off(&self) -> Result<Option<bool>, ArgError> {
        match (self.has("--on"), self.has("--off")) {
            (true, true) => Err(ArgError::new(
                "--on and --off contradict each other — pass one",
            )),
            (true, false) => Ok(Some(true)),
            (false, true) => Ok(Some(false)),
            (false, false) => Ok(None),
        }
    }

    /// Every value given for `flag`, in order.
    pub(crate) fn values(&self, flag: &str) -> Vec<&str> {
        self.values
            .iter()
            .filter(|(f, _)| f == flag)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    /// The value for `flag`; refuses it given twice rather than guessing.
    pub(crate) fn value(&self, flag: &str) -> Result<Option<&str>, ArgError> {
        match self.values(flag).as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            _ => Err(ArgError::new(format!("{flag} given twice"))),
        }
    }
}

/// Refuse every argument, for a verb that takes none.
pub(crate) fn no_args(args: &[String], verb: &str) -> Result<(), ArgError> {
    match args.first() {
        Some(a) => Err(ArgError::unexpected(verb, a, verb)),
        None => Ok(()),
    }
}

/// A flag given where `flag`'s value belongs is a missing value.
fn refuse_flag(flag: &str, value: &str) -> Result<(), ArgError> {
    if value.starts_with("--") {
        return Err(ArgError::new(format!(
            "`{flag}` needs a value; write one that starts with `--` as `{flag}=<value>`"
        )));
    }
    Ok(())
}

/// Take `flag`'s value out of `args`, for a verb that hands the rest to
/// another parser.
#[cfg(feature = "tenancy")]
pub(crate) fn take_valued_flag(
    args: &[String],
    flag: &str,
) -> Result<(Option<String>, Vec<String>), ArgError> {
    let (mut found, mut rest) = (Vec::new(), Vec::new());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == flag {
            let v = iter
                .next()
                .ok_or_else(|| ArgError::new(format!("{flag} requires a value")))?;
            refuse_flag(flag, v)?;
            found.push(v.clone());
        } else if let Some(v) = arg.strip_prefix(flag).and_then(|a| a.strip_prefix('=')) {
            found.push(v.to_owned());
        } else {
            rest.push(arg.clone());
        }
    }
    if found.len() > 1 {
        return Err(ArgError::new(format!("{flag} given twice")));
    }
    Ok((found.pop(), rest))
}

/// Split `args` per `spec`, refusing unknown flags and extra positionals.
/// `--help` / `-h` return the usage as a validation error, never run the verb.
pub(crate) fn parse(args: &[String], spec: &Spec<'_>) -> Result<Parsed, ArgError> {
    let mut out = Parsed {
        positionals: Vec::new(),
        switches: Vec::new(),
        values: Vec::new(),
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let a = arg.as_str();
        if a == "--help" || a == "-h" {
            return Err(ArgError::help_text(spec.usage));
        }
        // `--flag=value`, for a flag the verb knows.
        if let Some((flag, v)) = a.split_once('=').filter(|_| a.starts_with('-')) {
            if spec.valued.contains(&flag) {
                out.values.push((flag.to_owned(), v.to_owned()));
                continue;
            }
            if spec.switches.contains(&flag) {
                return Err(ArgError::new(format!("{flag} takes no value")));
            }
        }
        if spec.switches.contains(&a) {
            out.switches.push(a.to_owned());
        } else if spec.valued.contains(&a) {
            // `--password --superuser` is a missing value, not a password.
            let v = iter
                .next()
                .cloned()
                .ok_or_else(|| ArgError::new(format!("{a} requires a value")))?;
            refuse_flag(a, &v)?;
            out.values.push((a.to_owned(), v));
        } else if a.starts_with('-') || out.positionals.len() == spec.max_positionals {
            return Err(ArgError::unexpected(spec.verb, a, spec.usage));
        } else {
            out.positionals.push(a.to_owned());
        }
    }
    Ok(out)
}
