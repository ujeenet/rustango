//! A CSV file read line by line, with limits, and the types its columns fit.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};

use crate::{DynColumn, DynIdent, DynModelError, DynType};

/// `file` with `\n` at the end of every line and a stop at the limits, so the
/// parser's line count is right and one open quote cannot fill the memory.
struct Lines<R> {
    file: R,
    read: u64,
    /// Bytes given to the parser, which counts no `\r` of a line end.
    given: u64,
    /// Where the line being read must end, in [`Self::given`].
    line_end: u64,
    max_line: u64,
    max_bytes: u64,
    /// A `\r` whose next byte is not read yet.
    held: bool,
    last: u8,
    /// The parser asked for more after the end.
    over: bool,
}

impl<R: Read> Read for Lines<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.len() < 2 {
            return Err(io::Error::other("the buffer is too small"));
        }
        loop {
            let start = usize::from(self.held);
            if self.held {
                buf[0] = b'\r';
            }
            let n = self.file.read(&mut buf[start..])?;
            self.read += n as u64;
            if self.read > self.max_bytes {
                let n = self.max_bytes;
                return Err(io::Error::other(format!(
                    "the file is larger than {n} bytes"
                )));
            }
            if n > 0 && self.given >= self.line_end {
                return Err(too_long(self.max_line));
            }
            self.held = false;
            let mut end = start + n;
            if n == 0 {
                if self.last != b'\n' {
                    buf[end] = b'\n';
                    end += 1;
                    self.last = b'\n';
                }
                self.given += end as u64;
                self.over = end == 0;
                return Ok(end);
            }
            self.last = buf[end - 1];
            if self.last == b'\r' {
                self.held = true;
                end -= 1;
            }
            let mut kept = 0;
            for at in 0..end {
                if buf[at] == b'\r' && at + 1 < end && buf[at + 1] == b'\n' {
                    continue;
                }
                buf[kept] = buf[at];
                kept += 1;
            }
            if kept > 0 {
                self.given += kept as u64;
                return Ok(kept);
            }
        }
    }
}

fn too_long(max: u64) -> io::Error {
    let why = format!("it is longer than {max} bytes: is a quote not closed?");
    io::Error::other(why)
}

fn wrong(line: u64, why: impl Into<String>) -> DynModelError {
    let why = why.into();
    DynModelError::Csv { line, why }
}

/// One line of the file as text; `Err` when it is no text.
pub(super) struct Line {
    pub(super) line: u64,
    pub(super) bytes: u64,
    pub(super) cells: Result<Vec<String>, String>,
}

/// The header of a file, and its lines after it.
pub(super) struct Sheet<R> {
    csv: csv::Reader<Lines<R>>,
    record: csv::ByteRecord,
    pub(super) headers: Vec<String>,
}

impl<R: Read> Sheet<R> {
    pub(super) fn open(
        file: R,
        delimiter: u8,
        max_line: u64,
        max_bytes: u64,
        max_headers: usize,
    ) -> Result<Self, DynModelError> {
        let lines = Lines {
            file,
            read: 0,
            given: 0,
            line_end: 0,
            max_line,
            max_bytes,
            held: false,
            last: b'\n',
            over: false,
        };
        let csv = csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            .delimiter(delimiter)
            .from_reader(lines);
        let mut sheet = Self {
            csv,
            record: csv::ByteRecord::new(),
            headers: Vec::new(),
        };
        let first = sheet.next()?.ok_or_else(|| wrong(1, "the file is empty"))?;
        let cells = first.cells.map_err(|why| wrong(first.line, why))?;
        if cells.len() > max_headers {
            let why = format!(
                "it has {} columns, and {max_headers} is the most",
                cells.len()
            );
            return Err(wrong(first.line, why));
        }
        sheet.headers = cells.iter().map(|h| h.trim().to_owned()).collect();
        Ok(sheet)
    }

    /// The next line that is not empty.
    pub(super) fn next(&mut self) -> Result<Option<Line>, DynModelError> {
        let start = self.csv.position().clone();
        let lines = self.csv.get_mut();
        lines.line_end = start.byte() + lines.max_line;
        let max = lines.max_line;
        let more = self.csv.read_byte_record(&mut self.record);
        let more = more.map_err(|e| {
            let why = match e.into_kind() {
                csv::ErrorKind::Io(e) => e.to_string(),
                other => format!("{other:?}"),
            };
            wrong(start.line(), why)
        })?;
        if !more {
            return Ok(None);
        }
        // Every line has an end, so only an open quote needs more than the file.
        if self.csv.get_ref().over {
            return Err(wrong(
                start.line(),
                "a quote is not closed in this line or after it",
            ));
        }
        // Counted back from its end: empty lines before it are skipped.
        let breaks = self.record.iter().flatten().filter(|b| **b == b'\n');
        let line = self.csv.position().line();
        let line = line.saturating_sub(1 + breaks.count() as u64).max(1);
        let bytes = self.csv.position().byte() - start.byte();
        if bytes > max {
            return Err(wrong(line, too_long(max).to_string()));
        }
        let cells = self.record.iter().map(|c| std::str::from_utf8(c));
        let cells: Result<_, _> = cells.map(|c| c.map(str::to_owned)).collect();
        Ok(Some(Line {
            line,
            bytes,
            cells: cells.map_err(|_: std::str::Utf8Error| {
                "it is not UTF-8 text: save the file as UTF-8".to_owned()
            }),
        }))
    }
}

/// A column name for each header, as `Full name` is `full_name`. No two are
/// the same.
pub(super) fn column_names(headers: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(headers.len());
    let mut taken = HashSet::new();
    // The number to try next for each name.
    let mut next: HashMap<String, usize> = HashMap::new();
    for (i, header) in headers.iter().enumerate() {
        let words = header.split(|c: char| !c.is_ascii_alphanumeric());
        let words: Vec<_> = words.filter(|w| !w.is_empty()).collect();
        let mut name = words.join("_").to_ascii_lowercase();
        if name.is_empty() {
            name = format!("column_{}", i + 1);
        } else if name.starts_with(|c: char| c.is_ascii_digit()) {
            name.insert_str(0, "c_");
        }
        name.truncate(50);
        let name = name.trim_end_matches('_').to_owned();
        let mut free = name.clone();
        let n = next.entry(name.clone()).or_insert(2);
        while !taken.insert(free.clone()) {
            free = format!("{name}_{n}");
            *n += 1;
        }
        out.push(free);
    }
    out
}

/// What a column of texts fits, seen cell by cell.
pub(super) struct Guess {
    /// The types it still fits, the best first.
    fits: Vec<DynColumn>,
    seen: bool,
    longest: usize,
    before: u32,
    places: u32,
}

/// Digits before and after the point; `None` for a text that a number would
/// change, such as the postcode `01234`.
fn digits(text: &str) -> Option<(u32, u32)> {
    let plain = text.strip_prefix('-').unwrap_or(text);
    let (whole, part) = plain.split_once('.').unwrap_or((plain, "0"));
    let all = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let kept = all(whole) && all(part) && (whole == "0" || !whole.starts_with('0'));
    let places = plain.split_once('.').map_or(0, |(_, p)| p.len());
    kept.then_some((whole.len() as u32, places as u32))
}

impl Guess {
    pub(super) fn new(name: &DynIdent) -> Self {
        use DynType::{Bool, Date, DateTime, Decimal, I64};
        let fits = [Bool, I64, Decimal, Date, DateTime];
        Self {
            fits: fits.map(|ty| DynColumn::new(name.clone(), ty)).to_vec(),
            seen: false,
            longest: 0,
            before: 1,
            places: 0,
        }
    }

    pub(super) fn see(&mut self, cell: &str) {
        self.longest = self.longest.max(cell.chars().count());
        let cell = cell.trim();
        if cell.is_empty() {
            return;
        }
        self.seen = true;
        let number = digits(cell);
        if let Some((before, places)) = number {
            self.before = self.before.max(before);
            self.places = self.places.max(places);
        }
        self.fits.retain(|c| match c.ty {
            // `1` and `yes` are more often something else.
            DynType::Bool => ["true", "false"]
                .iter()
                .any(|b| cell.eq_ignore_ascii_case(b)),
            DynType::I64 | DynType::Decimal if number.is_none() => false,
            _ => c.value_from_text(cell).is_ok(),
        });
    }

    /// The first type every cell fits. It may be empty: later lines are not seen.
    pub(super) fn column(self, name: DynIdent) -> DynColumn {
        let fits = self.fits.into_iter().filter(|_| self.seen);
        let (before, places) = (self.before.max(10), self.places);
        let mut fits = fits.filter(|c| c.ty != DynType::Decimal || (places <= 10 && before <= 18));
        let column = match fits.next() {
            Some(c) if c.ty == DynType::Decimal => c.decimal(before + places, places),
            Some(c) => c,
            None if self.longest <= 255 => {
                DynColumn::new(name.clone(), DynType::String).max_length(255)
            }
            None => DynColumn::new(name.clone(), DynType::String),
        };
        DynColumn { name, ..column }.nullable()
    }
}
