//! `trace_id` and `span_id` on each line of the terminal and file logs, so a
//! line leads to its trace. The line is changed where it is written: the
//! formats have no place for a field that is not the event's own.

use std::io::{self, Write};

use opentelemetry::trace::TraceContextExt as _;
use opentelemetry::Context;
use tracing::Metadata;
use tracing_subscriber::fmt::writer::{BoxMakeWriter, MakeWriter};

use crate::request;

pub(crate) struct WithIds {
    inner: BoxMakeWriter,
    json: bool,
}

impl WithIds {
    pub(crate) fn new(inner: BoxMakeWriter, json: bool) -> Self {
        Self { inner, json }
    }
}

impl<'a> MakeWriter<'a> for WithIds {
    type Writer = Line<<BoxMakeWriter as MakeWriter<'a>>::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        Line {
            inner: self.inner.make_writer(),
            json: self.json,
        }
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Self::Writer {
        Line {
            inner: self.inner.make_writer_for(meta),
            json: self.json,
        }
    }
}

/// One line: the format writes it in one piece.
pub(crate) struct Line<W> {
    inner: W,
    json: bool,
}

impl<W: Write> Write for Line<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let ours = Context::map_current(|cx| {
            let span = cx.span().span_context().clone();
            span.is_valid()
                .then(|| (span.trace_id().to_string(), span.span_id().to_string()))
        });
        let request = request::current();
        let caller = request.as_deref().and_then(request::Request::caller_trace);
        match std::str::from_utf8(buf) {
            Ok(line) if ours.is_some() || caller.is_some() => {
                let ours = ours.as_ref().map(|(t, s)| (t.as_str(), s.as_str()));
                let line = with_ids(line, self.json, ours, caller);
                self.inner.write_all(line.as_bytes())?;
            }
            _ => self.inner.write_all(buf)?,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// rustango calls the caller's id `trace_id` too; two different ones on a line
/// would send you to the wrong trace.
fn with_ids(line: &str, json: bool, ours: Option<(&str, &str)>, caller: Option<&str>) -> String {
    const NAME: &str = "trace_id";
    let mut out = String::with_capacity(line.len() + 96);
    let mut rest = line;
    while let Some(at) = caller.and_then(|id| rest.find(id)) {
        let end = at + caller.map_or(0, str::len);
        let head = &rest[..at];
        // Between the name and the id are `="`, `":"` and perhaps colours.
        match head.rfind(NAME).filter(|n| at - n < NAME.len() + 20) {
            Some(name) if !head[..name].ends_with('_') => {
                out.push_str(&head[..name]);
                out.push_str("caller_");
                out.push_str(&rest[name..end]);
            }
            _ => out.push_str(&rest[..end]),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    let Some((trace, span)) = ours else {
        return out;
    };
    let text = out.trim_end_matches('\n').len();
    let end = out.split_off(text);
    if json && out.ends_with('}') {
        out.pop();
        out.push_str(&format!(r#","trace_id":"{trace}","span_id":"{span}"}}"#));
    } else {
        out.push_str(&format!(" trace_id={trace} span_id={span}"));
    }
    out + &end
}

#[cfg(test)]
mod tests {
    use super::*;

    const CALLER: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

    #[test]
    fn a_line_gets_our_ids_and_keeps_the_callers_apart() {
        for (json, line, says) in [
            (
                false,
                format!("INFO http.request{{trace_id=\"{CALLER}\"}}: hello\n"),
                format!(
                    "INFO http.request{{caller_trace_id=\"{CALLER}\"}}: hello trace_id=aa span_id=bb\n"
                ),
            ),
            (
                false,
                format!("\u{1b}[3mtrace_id\u{1b}[0m\u{1b}[2m=\u{1b}[0m\"{CALLER}\"\n\n"),
                format!(
                    "\u{1b}[3mcaller_trace_id\u{1b}[0m\u{1b}[2m=\u{1b}[0m\"{CALLER}\" trace_id=aa span_id=bb\n\n"
                ),
            ),
            (
                true,
                format!("{{\"span\":{{\"trace_id\":\"{CALLER}\"}}}}\n"),
                format!(
                    "{{\"span\":{{\"caller_trace_id\":\"{CALLER}\"}},\"trace_id\":\"aa\",\"span_id\":\"bb\"}}\n"
                ),
            ),
            (
                false,
                format!("saw {CALLER} and my_trace_id={CALLER}\n"),
                format!("saw {CALLER} and my_trace_id={CALLER} trace_id=aa span_id=bb\n"),
            ),
        ] {
            assert_eq!(with_ids(&line, json, Some(("aa", "bb")), Some(CALLER)), says);
        }
        assert_eq!(with_ids("plain\n", true, None, None), "plain\n");
    }
}
