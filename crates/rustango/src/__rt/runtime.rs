//! Runtime glue for `#[rustango::main]`.

/// Lets `#[rustango::main]` resolve `tokio::main` through the rustango
/// facade, so apps need no direct `tokio` dependency.
pub use tokio;

/// Stack of the thread `#[rustango::main]` runs on: Windows gives the
/// real main thread only 1 MiB, too little for a debug build.
pub const MAIN_STACK_SIZE: usize = 8 * 1024 * 1024;

/// Run `body` on a thread named `main` with `stack_size` bytes of
/// stack, and pass its exit code through; a panic in it resumes here.
pub fn run_on_main_thread<F>(stack_size: usize, body: F) -> std::process::ExitCode
where
    F: FnOnce() -> std::process::ExitCode + Send + 'static,
{
    let thread = std::thread::Builder::new()
        .name("main".to_owned())
        .stack_size(stack_size)
        .spawn(body)
        .expect("failed to spawn the main thread");
    match thread.join() {
        Ok(code) => code,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// `#[rustango::main]`'s default filter: `RUST_LOG` from `./.env`, else
/// `info,sqlx=warn`. Sets no env vars, searches no parent dirs.
pub fn main_default_filter() -> String {
    dotenv_value("RUST_LOG")
        .filter(|v| tracing_subscriber::EnvFilter::try_new(v).is_ok())
        .unwrap_or_else(|| crate::logging::DEFAULT_FILTER.to_owned())
}

/// `#[rustango::main]`'s format: `RUSTANGO__LOGGING__FORMAT` from the
/// env, else from `./.env`; `full` when unset or unknown.
pub fn main_format() -> crate::logging::Format {
    const KEY: &str = "RUSTANGO__LOGGING__FORMAT";
    let Some(name) = std::env::var(KEY).ok().or_else(|| dotenv_value(KEY)) else {
        return crate::logging::Format::Full;
    };
    crate::logging::Format::from_name(&name).unwrap_or_else(|| {
        eprintln!("rustango: unknown {KEY}={name:?}; using full");
        crate::logging::Format::Full
    })
}

/// First `key` in `./.env`; none if the file is missing or has a
/// bad line, so a broken `.env` never stops startup.
fn dotenv_value(key: &str) -> Option<String> {
    // Through the shared reader: dotenvy drops a UTF-8 BOM but not UTF-16.
    let text = match crate::text_file::read(std::path::Path::new(".env")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("rustango: ignoring {key} in .env: {e}");
            return None;
        }
    };
    match lookup_in(&text, key) {
        Ok(found) => found,
        Err(note) => {
            eprintln!("rustango: ignoring {key} in .env: {note}");
            None
        }
    }
}

/// First `key` in `text`. The error names the bad line by number: dotenvy's own
/// message quotes the line, which may hold a password.
fn lookup_in(text: &str, key: &str) -> Result<Option<String>, String> {
    let mut found = None;
    for item in dotenvy::from_read_iter(std::io::Cursor::new(text)) {
        match item {
            Ok((k, value)) if k == key && found.is_none() => found = Some(value),
            Ok(_) => {}
            Err(dotenvy::Error::LineParse(line, _)) => {
                let at = text
                    .find(&line)
                    .map_or(0, |i| text[..i].matches('\n').count());
                return Err(format!("cannot parse line {}", at + 1));
            }
            Err(_) => return Err("cannot read the file".to_owned()),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    /// A bad line is reported by number, never quoted.
    #[test]
    fn a_bad_env_line_is_named_by_number_not_quoted() {
        let text = "A=1\nSMTP_PASSWORD=two words\nDATABASE_URL='postgres://u:hunter2@h/db\nB=2\n";
        let note = super::lookup_in(text, "B").unwrap_err();
        assert_eq!(note, "cannot parse line 2");
        let note = super::lookup_in("A=1\nTOKEN='hunter2\nB=2\n", "B").unwrap_err();
        assert!(
            !note.contains("hunter2") && note.contains("line 2"),
            "{note}"
        );
        assert_eq!(
            super::lookup_in("A=1\nB=2\n", "B"),
            Ok(Some("2".to_owned()))
        );
    }
}
