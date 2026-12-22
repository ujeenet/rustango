//! Engine v2 migrations a library crate ships into a project.
//!
//! The library keeps its chain as an ordinary app folder in its own repo
//! and embeds it. Its sync command ([`Library::sync_on`]) writes the files
//! into the project's `<app>/migrations/` with a `library.marker`
//! [`Marker`]. The files then run as project files; the marker makes the
//! folder the library's: `make`, `squash`, `rebase` and `merge` refuse it,
//! every load checks the files against it, and `adopt` leaves its tables
//! to the library.
//!
//! ```no_run
//! // In the library crate (the files are usually
//! // `rustango::embed_migrations!("migrations_v2/blog/migrations")`):
//! pub const MIGRATIONS_V2: &[(&str, &str)] = &[];
//! rustango::register_library!(MIGRATIONS_V2);
//!
//! // Its `manage blog sync` command, with `ctx.pool()`:
//! async fn sync(pool: &rustango::sql::Pool) -> Result<(), rustango::migrate::library::LibraryError> {
//!     let lib = rustango::migrate::library::Library::new(
//!         env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"), MIGRATIONS_V2)?;
//!     lib.sync_on(std::path::Path::new("migrations"), pool).await?;
//!     Ok(())
//! }
//! # fn main() {}
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::v2::load::Loaded;
use super::v2::{Code, LoadError};
use super::MigrateError;
use crate::sql::Pool;

/// The marker's file name, in the library's app folder. JSON, but not
/// `*.json`: every migration reader skips it, old releases included.
pub const MARKER_FILE: &str = "library.marker";

/// The marker format this release reads and writes.
pub const MARKER_FORMAT: u32 = 1;

/// `library.marker`: which crate owns an app folder, and what it shipped.
/// Read-only: [`Library::new`] builds it, [`Marker::read`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Marker {
    pub(crate) crate_name: String,
    pub(crate) version: String,
    pub(crate) app: String,
    /// Each table the chain creates or adopts, to the first file that has it.
    pub(crate) tables: BTreeMap<String, String>,
    pub(crate) files: Vec<MarkerFile>,
}

/// One shipped file in a [`Marker`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct MarkerFile {
    id: String,
    checksum: String,
}

impl MarkerFile {
    /// The file id (its stem).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The file's engine v2 checksum, as the ledger records it.
    #[must_use]
    pub fn checksum(&self) -> &str {
        &self.checksum
    }
}

/// The marker on disk.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkerDoc {
    format: u32,
    #[serde(rename = "crate")]
    crate_name: String,
    version: String,
    app: String,
    tables: BTreeMap<String, String>,
    files: Vec<MarkerFile>,
}

/// Why a marker does not read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MarkerError {
    /// Not JSON, an unknown key, or a missing one.
    #[error("not a library marker: {0}")]
    Json(#[from] serde_json::Error),
    /// A format this release does not read.
    #[error("marker format {0}: this rustango reads 1 to {MARKER_FORMAT} (upgrade rustango for a newer one)")]
    Format(u64),
    /// An app label that is not `[a-z][a-z0-9_]*`.
    #[error("app `{0}` is not a label of a-z, 0-9 and _")]
    App(String),
    /// A file id that is not `<NNNN>_<slug>`, or a table's file it does not list.
    #[error("file `{0}` is not one of its files, or not a migration id")]
    File(String),
}

/// Why a library chain does not load, sync or match its marker.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LibraryError {
    /// The library's own files do not load as one engine v2 app.
    #[error("{krate}: its migrations do not load: {source}")]
    Load {
        krate: String,
        #[source]
        source: Box<MigrateError>,
    },
    /// The library embeds no file.
    #[error("{krate}: it embeds no migration file")]
    Empty { krate: String },
    /// The app label is not `[a-z][a-z0-9_]*`, or it is the project's or the framework's.
    #[error(
        "{krate}: app label `{app}` must be a-z, 0-9 and _, and not `project` or a framework \
         label: give the folder its own name"
    )]
    App { krate: String, app: String },
    /// An embedded name that is not a migration id.
    #[error("{krate}: `{name}` is not a migration file name (`<NNNN>_<slug>`)")]
    FileName { krate: String, name: String },
    /// A file with `requires`: it would tie the library to project ids.
    #[error("{krate}: {id} has `requires`: a library file cannot name project ids")]
    Requires { krate: String, id: String },
    /// Two linked crates register a chain for one app.
    #[error("crates {} all register a migration chain for app `{app}`", crates.join(", "))]
    Duplicate { app: String, crates: Vec<String> },
    /// A file on disk differs from what the library shipped (a hand edit).
    #[error(
        "{krate}: {} differs from the file it shipped; restore it (delete it and sync again), \
         and change the library instead", path.display()
    )]
    Edited { krate: String, path: PathBuf },
    /// This release changed or dropped a file an earlier release shipped.
    #[error(
        "{krate} {version} changes `{id}`, which {krate} {was} shipped: a library chain is \
         append-only (a release bug: report it to the crate)"
    )]
    Changed {
        krate: String,
        version: String,
        was: String,
        id: String,
    },
    /// A JSON file in the library's folder that the library does not ship.
    #[error("{krate}: {} is not one of its files; move it to your own app folder", path.display())]
    Foreign { krate: String, path: PathBuf },
    /// The folder holds another crate's chain.
    #[error("{krate}: {} belongs to {owner} (app `{app}`)", folder.display())]
    Taken {
        krate: String,
        folder: PathBuf,
        owner: String,
        app: String,
    },
    /// The project's migrations do not read, or mix engine v1 and v2.
    #[error("{krate}: the project's migrations: {source}")]
    Project {
        krate: String,
        #[source]
        source: Box<MigrateError>,
    },
    /// A project file changes one of the library's tables.
    #[error("{krate}: {source}")]
    Owned {
        krate: String,
        #[source]
        source: Box<MigrateError>,
    },
    /// A marker that does not read.
    #[error("{}: {source}", path.display())]
    Marker {
        path: PathBuf,
        #[source]
        source: MarkerError,
    },
    /// A read or write failed.
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl LibraryError {
    fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Self + '_ {
        move |source| Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// `[a-z][a-z0-9_]*`: an app label that is also a safe folder name.
fn is_label(s: &str) -> bool {
    let mut b = s.bytes();
    b.next().is_some_and(|c| c.is_ascii_lowercase())
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// A migration id, so a safe file name.
fn is_id(s: &str) -> bool {
    super::v2::load::check_name(s, s).is_ok()
}

impl Marker {
    /// The marker in `folder`, `None` when it has none.
    ///
    /// # Errors
    /// [`LibraryError::Marker`] for a marker that does not read;
    /// [`LibraryError::Io`] when it cannot be read.
    pub fn read(folder: &Path) -> Result<Option<Self>, LibraryError> {
        let path = folder.join(MARKER_FILE);
        if !path.is_file() {
            return Ok(None);
        }
        let text = crate::text_file::read(&path).map_err(LibraryError::io(&path))?;
        Self::parse(&text)
            .map(Some)
            .map_err(|source| LibraryError::Marker { path, source })
    }

    fn parse(text: &str) -> Result<Self, MarkerError> {
        let v: serde_json::Value = serde_json::from_str(text)?;
        // The format first: a newer marker may have keys this one refuses.
        let format = v.get("format").and_then(serde_json::Value::as_u64);
        match format {
            Some(f) if (1..=u64::from(MARKER_FORMAT)).contains(&f) => {}
            Some(f) => return Err(MarkerError::Format(f)),
            None => return Err(MarkerError::Format(0)),
        }
        let d: MarkerDoc = serde_json::from_value(v)?;
        if !is_label(&d.app) {
            return Err(MarkerError::App(d.app));
        }
        if let Some(f) = d.files.iter().find(|f| !is_id(&f.id)) {
            return Err(MarkerError::File(f.id.clone()));
        }
        if let Some(id) = d
            .tables
            .values()
            .find(|id| !d.files.iter().any(|f| f.id == **id))
        {
            return Err(MarkerError::File(id.clone()));
        }
        Ok(Self {
            crate_name: d.crate_name,
            version: d.version,
            app: d.app,
            tables: d.tables,
            files: d.files,
        })
    }

    fn to_json(&self) -> String {
        let d = MarkerDoc {
            format: MARKER_FORMAT,
            crate_name: self.crate_name.clone(),
            version: self.version.clone(),
            app: self.app.clone(),
            tables: self.tables.clone(),
            files: self.files.clone(),
        };
        let mut s = serde_json::to_string_pretty(&d).expect("a marker serializes");
        s.push('\n');
        s
    }

    /// The crate that ships the files (its Cargo package name).
    #[must_use]
    pub fn crate_name(&self) -> &str {
        &self.crate_name
    }

    /// The crate version that wrote the marker.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The app label of every file, and the folder's name.
    #[must_use]
    pub fn app(&self) -> &str {
        &self.app
    }

    /// Every table the chain creates or adopts, sorted.
    pub fn tables(&self) -> impl Iterator<Item = &str> {
        self.tables.keys().map(String::as_str)
    }

    /// Every file, in id order.
    #[must_use]
    pub fn files(&self) -> &[MarkerFile] {
        &self.files
    }

    pub(crate) fn owns(&self, table: &str) -> bool {
        self.tables.contains_key(table)
    }

    fn checksum_of(&self, id: &str) -> Option<&str> {
        self.files
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.checksum.as_str())
    }
}

/// A library's embedded chain, loaded and checked.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Library {
    marker: Marker,
    /// `(id, text)`, in id order.
    files: Vec<(String, String)>,
}

/// What [`Library::sync`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SyncReport {
    /// The library's app folder in the project.
    pub folder: PathBuf,
    /// Each file written; files already in place are left alone.
    pub written: Vec<PathBuf>,
    /// The project is on engine v1: only the marker was written, so
    /// `dbmigrate adopt` leaves the library's tables to its chain. Sync
    /// again after `adopt` to write the files.
    pub marker_only: bool,
    /// With [`Self::marker_only`]: the server does not run engine v2
    /// (MariaDB), so the project stays on engine v1 and `makemigrations`
    /// makes the library's tables. Only [`Library::sync_on`] asks it.
    pub server_v1_only: bool,
    /// With [`Self::marker_only`]: the library's tables the project's v1
    /// chain holds, which its chain takes over at `adopt`.
    pub taken: Vec<String>,
}

impl Library {
    /// Load the embedded files of `crate_name` at `version` (one
    /// `embed_migrations!` folder) as one engine v2 app.
    ///
    /// # Errors
    /// [`LibraryError::Load`] when a file does not load or replay,
    /// [`LibraryError::Empty`], [`LibraryError::FileName`],
    /// [`LibraryError::App`] for a bad or reserved label, and
    /// [`LibraryError::Requires`].
    pub fn new(
        crate_name: &str,
        version: &str,
        files: &[(&str, &str)],
    ) -> Result<Self, LibraryError> {
        let krate = || crate_name.to_owned();
        let load = |e: LoadError| LibraryError::Load {
            krate: krate(),
            source: Box::new(e.into()),
        };
        // The names first: each becomes a file name in the project.
        if let Some((name, _)) = files.iter().find(|(s, _)| !is_id(s)) {
            return Err(LibraryError::FileName {
                krate: krate(),
                name: (*name).to_owned(),
            });
        }
        let project = super::v2::load::load_embedded(&[files]).map_err(load)?;
        let mut all: Vec<&Loaded> = project.files.iter().chain(project.kept.values()).collect();
        all.sort_by(|a, b| a.file.id.cmp(&b.file.id));
        let Some(first) = all.first() else {
            return Err(LibraryError::Empty { krate: krate() });
        };
        let app = first.file.app.clone();
        if !is_label(&app)
            || app == "project"
            || super::v2::system::is_system_app(&app)
            || app.starts_with("rustango")
        {
            return Err(LibraryError::App {
                krate: krate(),
                app,
            });
        }
        if let Some(f) = all.iter().find(|f| !f.file.requires.is_empty()) {
            return Err(LibraryError::Requires {
                krate: krate(),
                id: f.file.id.clone(),
            });
        }
        let mut first_in: BTreeMap<String, String> = BTreeMap::new();
        let states = super::v2::load::replay_with(&project, |_, i, st| {
            for t in st.tables.keys() {
                first_in
                    .entry(t.to_string())
                    .or_insert_with(|| project.files[i].file.id.clone());
            }
        })
        .map_err(load)?;
        let last: BTreeSet<String> = states
            .values()
            .flat_map(|s| s.tables.keys().map(ToString::to_string))
            .collect();
        first_in.retain(|t, _| last.contains(t));
        let marker = Marker {
            crate_name: krate(),
            version: version.to_owned(),
            app,
            tables: first_in,
            files: all
                .iter()
                .map(|l| MarkerFile {
                    id: l.file.id.clone(),
                    checksum: l.checksum.clone(),
                })
                .collect(),
        };
        let mut files: Vec<(String, String)> = files
            .iter()
            .map(|(s, t)| ((*s).to_owned(), (*t).to_owned()))
            .collect();
        files.sort();
        Ok(Self { marker, files })
    }

    /// The library this binary links for app `app`, from
    /// [`register_library!`](crate::register_library); `None` when none is.
    ///
    /// # Errors
    /// [`LibraryError::Duplicate`] when two crates register `app`; the
    /// errors of [`Library::new`] when its chain does not load.
    pub fn registered(app: &str) -> Result<Option<Self>, LibraryError> {
        let mine: Vec<&LibraryEntry> = inventory::iter::<LibraryEntry>
            .into_iter()
            .filter(|e| e.app().as_deref() == Some(app))
            .collect();
        match mine.as_slice() {
            [] => Ok(None),
            [e] => Self::new(e.crate_name, e.version, e.files).map(Some),
            many => Err(LibraryError::Duplicate {
                app: app.to_owned(),
                crates: many.iter().map(|e| e.crate_name.to_owned()).collect(),
            }),
        }
    }

    /// The marker this release writes.
    #[must_use]
    pub fn marker(&self) -> &Marker {
        &self.marker
    }

    /// The app label: the folder is `<project root>/<app>/migrations`.
    #[must_use]
    pub fn app(&self) -> &str {
        &self.marker.app
    }

    /// Write the chain and its marker into the project around the
    /// migrations dir `dir`. On an engine v1 project only the marker is
    /// written. Files already in place are kept; nothing is written when
    /// any refusal applies.
    ///
    /// # Errors
    /// [`LibraryError::Edited`] for a hand-edited file, [`LibraryError::Changed`]
    /// when this release changes or drops a file the marker's release
    /// shipped, [`LibraryError::Foreign`] for a file the library does not
    /// ship, [`LibraryError::Taken`] for another crate's folder,
    /// [`LibraryError::Project`] for a mixed or unreadable project, and
    /// [`LibraryError::Owned`] when a project file owns one of its tables.
    pub fn sync(&self, dir: &Path) -> Result<SyncReport, LibraryError> {
        self.sync_as(dir, false)
    }

    /// [`Self::sync`] for the database behind `pool`: when its server does
    /// not run engine v2 (MariaDB), a project with no migration yet gets only
    /// the marker too, as its files would be of no use. A server that does
    /// not answer in 3 seconds is not asked.
    ///
    /// # Errors
    /// As [`Self::sync`].
    pub async fn sync_on(&self, dir: &Path, pool: &Pool) -> Result<SyncReport, LibraryError> {
        self.sync_as(dir, super::v2::ledger::refusal(pool).await.is_some())
    }

    fn sync_as(&self, dir: &Path, server_v1: bool) -> Result<SyncReport, LibraryError> {
        let m = &self.marker;
        let krate = || m.crate_name.clone();
        let project_err = |e: MigrateError| LibraryError::Project {
            krate: krate(),
            source: Box::new(e),
        };
        let root = super::file::project_root_of(dir);
        let folder = root.join(&m.app).join("migrations");
        let old = Marker::read(&folder)?;
        if let Some(old) = &old {
            if old.crate_name != m.crate_name || old.app != m.app {
                return Err(LibraryError::Taken {
                    krate: krate(),
                    folder,
                    owner: old.crate_name.clone(),
                    app: old.app.clone(),
                });
            }
            for f in &old.files {
                if m.checksum_of(&f.id) != Some(f.checksum.as_str()) {
                    return Err(LibraryError::Changed {
                        krate: krate(),
                        version: m.version.clone(),
                        was: old.version.clone(),
                        id: f.id.clone(),
                    });
                }
            }
        }
        let engine = super::ProjectEngine::of_project(dir).map_err(project_err)?;
        if let super::ProjectEngine::Mixed { v1, v2 } = engine {
            return Err(project_err(MigrateError::MixedEngine { v1, v2 }));
        }
        // Only real v1 files, or the server, hold the project on engine v1; a
        // fresh one takes the files.
        let v1 = v1_files(dir).map_err(project_err)?;
        let server_v1_only = server_v1 && matches!(engine, super::ProjectEngine::V1);
        let marker_only = !v1.is_empty() || server_v1_only;
        let mut taken = Vec::new();
        let mut todo: Vec<(PathBuf, &str)> = Vec::new();
        if marker_only {
            let held = v1_tables(&v1);
            taken = m
                .tables()
                .filter(|t| held.contains(*t))
                .map(str::to_owned)
                .collect();
        } else {
            let on_disk = json_files(&folder)?;
            for path in &on_disk {
                let Some(want) = m.checksum_of(&stem(path)) else {
                    return Err(LibraryError::Foreign {
                        krate: krate(),
                        path: path.clone(),
                    });
                };
                if checksum_at(path)?.as_deref() != Some(want) {
                    return Err(LibraryError::Edited {
                        krate: krate(),
                        path: path.clone(),
                    });
                }
            }
            refuse_owned_elsewhere(dir, &folder, m).map_err(|e| LibraryError::Owned {
                krate: krate(),
                source: Box::new(e.into()),
            })?;
            // Paths from the checked ids, never from raw embedded names.
            for (id, text) in &self.files {
                let path = folder.join(format!("{id}.json"));
                if !on_disk.contains(&path) {
                    todo.push((path, text));
                }
            }
        }
        std::fs::create_dir_all(&folder).map_err(LibraryError::io(&folder))?;
        let mut written = Vec::new();
        for (path, text) in todo {
            write_whole(&path, text)?;
            written.push(path);
        }
        // Each file whole, the marker last: a sync cut short leaves shipped
        // files the next sync accepts.
        if old.as_ref() != Some(m) {
            write_whole(&folder.join(MARKER_FILE), &m.to_json())?;
        }
        Ok(SyncReport {
            folder,
            written,
            marker_only,
            server_v1_only,
            taken,
        })
    }
}

/// Write `text` to a temp file beside `path`, then rename it into place.
fn write_whole(path: &Path, text: &str) -> Result<(), LibraryError> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&tmp, text).map_err(LibraryError::io(&tmp))?;
    std::fs::rename(&tmp, path).map_err(LibraryError::io(path))
}

/// The engine v1 migrations in the project around `dir`.
fn v1_files(dir: &Path) -> Result<Vec<super::file::Migration>, MigrateError> {
    let mut out = Vec::new();
    for folder in super::file::project_migration_dirs(dir) {
        let v1 = super::engine::read_folder(&folder)?
            .iter()
            .any(|f| f.engine == super::engine::FileEngine::V1);
        if v1 {
            out.extend(super::file::list_dir(&folder)?);
        }
    }
    Ok(out)
}

/// Every table the v1 migrations `migs` leave, in any scope.
fn v1_tables(migs: &[super::file::Migration]) -> BTreeSet<String> {
    let all: Vec<&super::file::Migration> = migs.iter().collect();
    super::make::legacy_chain_snapshot(&all, &super::snapshot::SchemaSnapshot::default())
        .tables
        .into_iter()
        .map(|t| t.name)
        .collect()
}

/// One [`register_library!`](crate::register_library) entry. Built by the
/// macro; not meant to be written by hand.
#[doc(hidden)]
pub struct LibraryEntry {
    crate_name: &'static str,
    version: &'static str,
    files: &'static [(&'static str, &'static str)],
}

impl LibraryEntry {
    #[doc(hidden)]
    #[must_use]
    pub const fn new(
        crate_name: &'static str,
        version: &'static str,
        files: &'static [(&'static str, &'static str)],
    ) -> Self {
        Self {
            crate_name,
            version,
            files,
        }
    }

    /// The app label of its first file, read without loading the chain.
    fn app(&self) -> Option<String> {
        let (_, text) = self.files.first()?;
        let v = super::v2::json::parse(text).ok()?;
        v.get("app")?.as_str().map(str::to_owned)
    }
}

inventory::collect!(LibraryEntry);

/// Whether a linked crate registers a chain for `app`.
pub(crate) fn is_registered(app: &str) -> bool {
    inventory::iter::<LibraryEntry>
        .into_iter()
        .any(|e| e.app().as_deref() == Some(app))
}

/// Register the engine v2 chain a library crate ships (one
/// `embed_migrations!` folder), so a project's `check` and `apply` warn
/// when its synced files are of another release of the crate.
#[macro_export]
macro_rules! register_library {
    ($files:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::migrate::library::LibraryEntry::new(
                ::core::env!("CARGO_PKG_NAME"),
                ::core::env!("CARGO_PKG_VERSION"),
                $files,
            )
        }
    };
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned()
}

/// Every `*.json` in `folder`, sorted; none when it is missing.
fn json_files(folder: &Path) -> Result<Vec<PathBuf>, LibraryError> {
    if !folder.is_dir() {
        return Ok(Vec::new());
    }
    let mut out: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(LibraryError::io(folder))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    out.sort();
    Ok(out)
}

/// The engine v2 checksum of the file at `path`; `None` when it does not parse.
fn checksum_at(path: &Path) -> Result<Option<String>, LibraryError> {
    let text = crate::text_file::read(path).map_err(LibraryError::io(path))?;
    Ok(checksum_of(&text))
}

fn checksum_of(text: &str) -> Option<String> {
    let v = super::v2::json::parse(text).ok()?;
    super::v2::checksum::checksum(&v).ok()
}

/// Who owns a table: the one answer `load`, `adopt`, `make` and `sync` use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableOwner<'a> {
    /// A `rustango_*` table: the framework's system chain.
    Framework,
    /// A table a library marker lists.
    Library(&'a Marker),
    /// Any other table: the project's chains.
    Project,
}

impl<'a> TableOwner<'a> {
    pub(crate) fn of(table: &str, libraries: &'a [Marker]) -> Self {
        if Self::is_framework(table) {
            return Self::Framework;
        }
        libraries
            .iter()
            .find(|m| m.owns(table))
            .map_or(Self::Project, Self::Library)
    }

    /// Whether `table` is the framework's, whatever the libraries.
    pub(crate) fn is_framework(table: &str) -> bool {
        table.starts_with(FRAMEWORK_PREFIX)
    }
}

/// A table `make` would create in `app`'s chain that a linked library
/// claims while its folder is not synced: the project would own it, and
/// every later sync of the library would be refused.
///
/// # Errors
/// [`Code::AppLabel`] naming the table and the crate.
pub(crate) fn refuse_unsynced<'t>(
    tables: impl IntoIterator<Item = &'t str>,
    app: &str,
    project: &super::v2::load::Project,
    at: &str,
) -> Result<(), LoadError> {
    // A folder with files is a chain already, synced or the library's own checkout.
    let has_files = |a: &str| project.files.iter().any(|f| f.file.app == a);
    let pending: Vec<(&LibraryEntry, String)> = inventory::iter::<LibraryEntry>
        .into_iter()
        .filter_map(|e| e.app().map(|a| (e, a)))
        .filter(|(_, a)| {
            a != app && !has_files(a) && !project.libraries.iter().any(|m| m.app == *a)
        })
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let loaded: Vec<Result<Marker, LibraryError>> = pending
        .iter()
        .map(|(e, _)| Library::new(e.crate_name, e.version, e.files).map(|l| l.marker))
        .collect();
    let linked: Vec<Marker> = loaded
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .cloned()
        .collect();
    for t in tables {
        if let TableOwner::Library(m) = TableOwner::of(t, &linked) {
            return Err(LoadError::new(
                Code::AppLabel,
                at,
                format!(
                    "`{t}` belongs to {} {} (app `{}`), not synced yet: run its sync command first",
                    m.crate_name, m.version, m.app
                ),
            ));
        }
        // TableOwner goes by markers; a library model its chain lacks, or whose
        // chain does not load, has none, so its app label decides.
        let label = crate::core::ModelEntry::for_table(t).and_then(|e| e.resolved_app_label());
        let Some(((e, a), r)) = pending
            .iter()
            .zip(&loaded)
            .find(|((_, a), _)| label == Some(a.as_str()))
        else {
            continue;
        };
        let why = match r {
            Err(err) => err.to_string(),
            Ok(_) => format!(
                "{} {}'s chain has no such table (a release bug: report it to the crate)",
                e.crate_name, e.version
            ),
        };
        return Err(LoadError::new(
            Code::AppLabel,
            at,
            format!("`{t}` is a model of app `{a}`, but {why}"),
        ));
    }
    Ok(())
}

/// The table prefix the framework's system chain owns.
const FRAMEWORK_PREFIX: &str = "rustango_";

/// The marker of each project folder that has one, checked against its
/// files: each shipped file present and unchanged, no other file, and the
/// folder named after the marker's app.
///
/// # Errors
/// [`Code::AppLabel`] for a marker in the flat folder or a misnamed
/// folder, [`Code::Edited`] for a changed file, [`Code::State`] for a
/// missing or foreign file, [`Code::File`] for a marker that does not read.
pub(crate) fn markers_of(
    root: &Path,
    folders: &[(PathBuf, Vec<crate::migrate::engine::RawFile>)],
) -> Result<Vec<Marker>, LoadError> {
    let mut out = Vec::new();
    for (folder, files) in folders {
        let at = folder.join(MARKER_FILE).display().to_string();
        let marker =
            Marker::read(folder).map_err(|e| LoadError::new(Code::File, &at, e.to_string()))?;
        let Some(m) = marker else { continue };
        let label = super::v2::adopt::app_label(root, folder);
        if label != m.app {
            return Err(LoadError::new(
                Code::AppLabel,
                &at,
                format!(
                    "the marker of {} names app `{}`, but the folder is `{label}`; a library's \
                     files go in `<project>/{}/migrations`",
                    m.crate_name, m.app, m.app
                ),
            ));
        }
        let sync = format!("run the sync command of {} {}", m.crate_name, m.version);
        for f in files {
            let id = stem(&f.path);
            let path = f.path.display().to_string();
            match m.checksum_of(&id) {
                None => {
                    return Err(LoadError::new(
                        Code::State,
                        path,
                        format!(
                            "{} does not ship this file, but its folder is the library's \
                             (`{MARKER_FILE}`): move it to your own app folder",
                            m.crate_name
                        ),
                    ))
                }
                Some(want) if checksum_of(&f.text).as_deref().is_some_and(|c| c != want) => {
                    return Err(LoadError::new(
                        Code::Edited,
                        path,
                        format!(
                            "differs from the file {} {} shipped: restore it (delete it and {sync}), \
                             and change the library instead",
                            m.crate_name, m.version
                        ),
                    ))
                }
                Some(_) => {}
            }
        }
        let have: BTreeSet<String> = files.iter().map(|f| stem(&f.path)).collect();
        let missing: Vec<&str> = m
            .files
            .iter()
            .filter(|f| !have.contains(&f.id))
            .map(|f| f.id.as_str())
            .collect();
        if !missing.is_empty() {
            return Err(LoadError::new(
                Code::State,
                &at,
                format!(
                    "{} {} ships {} that the folder lacks: {sync}",
                    m.crate_name,
                    m.version,
                    missing.join(", ")
                ),
            ));
        }
        out.push(m);
    }
    Ok(out)
}

/// A file outside a library's own app that changes one of its tables: a
/// create, alter, drop, rename, or a checkpoint that brings it in.
///
/// # Errors
/// [`Code::FrameworkTable`], naming the crate.
pub(crate) fn refuse_project_owned(
    files: &[Loaded],
    libraries: &[Marker],
) -> Result<(), LoadError> {
    if libraries.is_empty() {
        return Ok(());
    }
    for l in files {
        let owned = |t: &str| match TableOwner::of(t, libraries) {
            TableOwner::Library(m) if m.app != l.file.app => Some(m),
            _ => None,
        };
        let hit = l
            .file
            .state
            .iter()
            .flat_map(|s| s.tables.keys())
            .find_map(|t| owned(t).map(|m| (t.clone(), m, format!("{}#/state", l.at))));
        let hit = match hit {
            Some(h) => Some(h),
            None => super::v2::load::written_tables(l)?
                .into_iter()
                .find_map(|(t, at)| owned(&t).map(|m| (t, m, at))),
        };
        if let Some((t, m, at)) = hit {
            return Err(LoadError::new(
                Code::FrameworkTable,
                at,
                format!(
                    "`{t}` belongs to {} {} (app `{}`), but this project file changes it: a \
                     project that owns a library's tables cannot take the library's chain. \
                     Delete `{}/migrations` and keep the tables in your own chain",
                    m.crate_name, m.version, m.app, m.app
                ),
            ));
        }
    }
    Ok(())
}

/// [`refuse_project_owned`] over the project's other folders, before a
/// sync writes anything. Files that do not load are left to the loader.
fn refuse_owned_elsewhere(dir: &Path, folder: &Path, m: &Marker) -> Result<(), LoadError> {
    let mut loaded = Vec::new();
    for f in super::file::project_migration_dirs(dir) {
        if f == folder {
            continue;
        }
        let raw = crate::migrate::engine::read_folder(&f)
            .map_err(|e| LoadError::new(Code::Io, f.display().to_string(), e.to_string()))?;
        loaded.extend(
            raw.iter()
                .filter_map(|r| super::v2::load::load_file(&r.path, &r.text).ok()),
        );
    }
    refuse_project_owned(&loaded, std::slice::from_ref(m))
}

/// A refusal for `make`, `squash`, `rebase` and `merge` on a library's
/// folder: the library writes it.
///
/// # Errors
/// [`Code::AppLabel`] naming the crate; [`Code::File`] for a bad marker.
pub(crate) fn refuse_marked(folder: &Path) -> Result<(), LoadError> {
    let at = folder.display().to_string();
    match Marker::read(folder) {
        Ok(None) => Ok(()),
        Ok(Some(m)) => Err(LoadError::new(
            Code::AppLabel,
            at,
            format!(
                "app `{}` is owned by {} ({MARKER_FILE}): change it in the library, then run its \
                 sync command",
                m.app, m.crate_name
            ),
        )),
        Err(e) => Err(LoadError::new(Code::File, at, e.to_string())),
    }
}

/// A warning for each marker of another release than the library this
/// binary links: its files are stale until the sync command runs. A
/// registration that does not load is a warning too.
pub(crate) fn stale_warnings(libraries: &[Marker]) -> Vec<String> {
    libraries
        .iter()
        .filter_map(|m| match Library::registered(&m.app) {
            Ok(None) => None,
            Ok(Some(lib)) => (lib.marker != *m).then(|| {
                format!(
                    "`{}/migrations` holds {} {}, but this binary links {} {}: run its sync \
                     command and commit the files",
                    m.app, m.crate_name, m.version, lib.marker.crate_name, lib.marker.version
                )
            }),
            Err(e) => Some(format!("`{}/migrations`: {e}", m.app)),
        })
        .collect()
}

#[cfg(test)]
#[path = "library_tests.rs"]
mod tests;
