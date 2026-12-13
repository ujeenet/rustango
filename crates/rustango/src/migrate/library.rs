//! Engine v2 migrations a library crate ships into a project.
//!
//! The library keeps its chain as an ordinary app folder in its own repo
//! and embeds it. Its sync command ([`Library::sync`]) writes the files
//! into the project's `<app>/migrations/` with a `library.toml`
//! [`Marker`]. The files then run as project files; the marker makes the
//! folder the library's: `make`, `squash`, `rebase` and `merge` refuse it,
//! every load checks the files against it, and `adopt` leaves its tables
//! to the library.
//!
//! ```ignore
//! // In the library crate:
//! pub const MIGRATIONS_V2: &[(&str, &str)] =
//!     rustango::embed_migrations!("migrations_v2/blog/migrations");
//! rustango::register_library!(MIGRATIONS_V2);
//!
//! // Its `manage blog sync` command:
//! let lib = rustango::migrate::library::Library::new(
//!     env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"), MIGRATIONS_V2)?;
//! lib.sync(std::path::Path::new("migrations"))?;
//! ```

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::v2::load::Loaded;
use super::v2::{Code, LoadError};

/// The marker's file name, in the library's app folder.
pub const MARKER_FILE: &str = "library.toml";

/// The marker format this release reads and writes.
pub const MARKER_FORMAT: u32 = 1;

/// `library.toml`: which crate owns an app folder, and what it shipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Marker {
    /// [`MARKER_FORMAT`] when written; a higher one is refused.
    pub format: u32,
    /// The crate that ships the files (its Cargo package name).
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// The crate version that wrote the marker.
    pub version: String,
    /// The app label of every file, and the folder's name.
    pub app: String,
    /// Every table the chain creates or adopts, sorted.
    pub tables: Vec<String>,
    /// Every file, in id order.
    pub files: Vec<MarkerFile>,
}

/// One shipped file in a [`Marker`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct MarkerFile {
    /// The file id (its stem).
    pub id: String,
    /// The file's engine v2 checksum, as the ledger records it.
    pub checksum: String,
}

impl MarkerFile {
    /// A file entry.
    #[must_use]
    pub fn new(id: impl Into<String>, checksum: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            checksum: checksum.into(),
        }
    }
}

/// Why a library chain does not load, sync or match its marker.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LibraryError {
    /// The library's own files do not load as one engine v2 app.
    #[error("{krate}: its migrations do not load: {msg}")]
    Chain { krate: String, msg: String },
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
    /// The folder holds another crate's chain, or the project owns one of
    /// the library's tables already.
    #[error("{krate}: {msg}")]
    Conflict { krate: String, msg: String },
    /// A marker that does not read.
    #[error("{}: {msg}", path.display())]
    Marker { path: PathBuf, msg: String },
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

impl Marker {
    /// The marker in `folder`, `None` when it has none.
    ///
    /// # Errors
    /// [`LibraryError::Marker`] for bad TOML, an unknown key or a newer
    /// format; [`LibraryError::Io`] when it cannot be read.
    pub fn read(folder: &Path) -> Result<Option<Self>, LibraryError> {
        let path = folder.join(MARKER_FILE);
        if !path.is_file() {
            return Ok(None);
        }
        let text = crate::text_file::read(&path).map_err(LibraryError::io(&path))?;
        Self::parse(&text)
            .map(Some)
            .map_err(|msg| LibraryError::Marker { path, msg })
    }

    fn parse(text: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Head {
            format: u32,
        }
        // The format first: a newer marker may have keys this one refuses.
        let head: Head = toml::from_str::<toml::Table>(text)
            .map_err(|e| e.message().to_owned())
            .and_then(|t| {
                toml::Value::Table(t)
                    .try_into()
                    .map_err(|_| "no integer `format`".to_owned())
            })?;
        if head.format > MARKER_FORMAT {
            return Err(format!(
                "marker format {} is newer than this rustango reads ({MARKER_FORMAT}): upgrade rustango",
                head.format
            ));
        }
        toml::from_str(text).map_err(|e| e.message().to_owned())
    }

    /// The marker as `library.toml` text.
    ///
    /// # Panics
    /// Never: every field is a string, an integer or a list of them.
    #[must_use]
    pub fn to_toml(&self) -> String {
        format!(
            "# Written by the sync command of {}; do not edit.\n{}",
            self.crate_name,
            toml::to_string(self).expect("a marker serializes")
        )
    }

    /// Whether the library's chain owns `table`.
    #[must_use]
    pub fn owns(&self, table: &str) -> bool {
        self.tables.iter().any(|t| t == table)
    }

    /// The first file's id: what a project file names in `depends_on`.
    #[must_use]
    pub fn root(&self) -> Option<&str> {
        self.files.first().map(|f| f.id.as_str())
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
}

impl Library {
    /// Load the embedded files of `crate_name` at `version` (one
    /// `embed_migrations!` folder) as one engine v2 app.
    ///
    /// # Errors
    /// [`LibraryError::Chain`]: a file does not load, the folder is empty or
    /// not engine v2, the label is `project` or a framework one, or a file
    /// has `requires` (it would tie the library to project ids).
    pub fn new(
        crate_name: &str,
        version: &str,
        files: &[(&str, &str)],
    ) -> Result<Self, LibraryError> {
        let chain = |msg: String| LibraryError::Chain {
            krate: crate_name.to_owned(),
            msg,
        };
        let project = super::v2::load::load_embedded(&[files]).map_err(|e| chain(e.to_string()))?;
        let mut all: Vec<&Loaded> = project.files.iter().chain(project.kept.values()).collect();
        all.sort_by(|a, b| a.file.id.cmp(&b.file.id));
        let Some(first) = all.first() else {
            return Err(chain("no migration files".into()));
        };
        let app = first.file.app.clone();
        if app == "project" || super::v2::system::is_system_app(&app) || app.starts_with("rustango")
        {
            return Err(chain(format!(
                "app label `{app}` is the project's or the framework's: give the folder its own name"
            )));
        }
        if let Some(f) = all.iter().find(|f| !f.file.requires.is_empty()) {
            return Err(chain(format!(
                "{} has `requires`: a library file cannot name project ids",
                f.at
            )));
        }
        let replayed = super::v2::load::replay(&project).map_err(|e| chain(e.to_string()))?;
        let tables: BTreeSet<String> = replayed
            .states
            .values()
            .flat_map(|s| s.tables.keys().map(ToString::to_string))
            .collect();
        let marker = Marker {
            format: MARKER_FORMAT,
            crate_name: crate_name.to_owned(),
            version: version.to_owned(),
            app,
            tables: tables.into_iter().collect(),
            files: all
                .iter()
                .map(|l| MarkerFile::new(l.file.id.clone(), l.checksum.clone()))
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
    /// [`register_library!`](crate::register_library).
    #[must_use]
    pub fn registered(app: &str) -> Option<Result<Self, LibraryError>> {
        inventory::iter::<LibraryEntry>
            .into_iter()
            .map(|e| Self::new(e.crate_name, e.version, e.files))
            // A registration that does not load is reported, not skipped.
            .find(|l| !matches!(l, Ok(l) if l.marker.app != app))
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
    /// migrations dir `dir`. On engine v1 only the marker is written.
    /// Files already in place are kept; nothing is written when any
    /// refusal applies.
    ///
    /// # Errors
    /// [`LibraryError::Edited`] for a hand-edited file, [`LibraryError::Changed`]
    /// when this release changes or drops a file the marker's release
    /// shipped, [`LibraryError::Foreign`] for a file the library does not
    /// ship, [`LibraryError::Conflict`] for another crate's folder, a mixed
    /// project, or a project chain that owns one of the library's tables.
    pub fn sync(&self, dir: &Path) -> Result<SyncReport, LibraryError> {
        let m = &self.marker;
        let conflict = |msg: String| LibraryError::Conflict {
            krate: m.crate_name.clone(),
            msg,
        };
        let root = super::file::project_root_of(dir);
        let folder = root.join(&m.app).join("migrations");
        let old = Marker::read(&folder)?;
        if let Some(old) = &old {
            if old.crate_name != m.crate_name || old.app != m.app {
                return Err(conflict(format!(
                    "{} belongs to {} (app `{}`)",
                    folder.display(),
                    old.crate_name,
                    old.app
                )));
            }
            for f in &old.files {
                if m.checksum_of(&f.id) != Some(f.checksum.as_str()) {
                    return Err(LibraryError::Changed {
                        krate: m.crate_name.clone(),
                        version: m.version.clone(),
                        was: old.version.clone(),
                        id: f.id.clone(),
                    });
                }
            }
        }
        let engine = super::ProjectEngine::of_project(dir).map_err(|e| conflict(e.to_string()))?;
        let marker_only = match engine {
            super::ProjectEngine::V1 => true,
            super::ProjectEngine::V2 { .. } => false,
            super::ProjectEngine::Mixed { .. } => {
                return Err(conflict(
                    "the project mixes engine v1 and v2 files: fix that first".into(),
                ))
            }
        };
        let mut todo: Vec<(PathBuf, &str)> = Vec::new();
        if !marker_only {
            let on_disk = json_files(&folder)?;
            for path in &on_disk {
                let id = stem(path);
                let Some(want) = m.checksum_of(&id) else {
                    return Err(LibraryError::Foreign {
                        krate: m.crate_name.clone(),
                        path: path.clone(),
                    });
                };
                if checksum_at(path)?.as_deref() != Some(want) {
                    return Err(LibraryError::Edited {
                        krate: m.crate_name.clone(),
                        path: path.clone(),
                    });
                }
            }
            refuse_owned_elsewhere(dir, &folder, m).map_err(|e| conflict(e.msg))?;
            for (stem, text) in &self.files {
                let path = folder.join(format!("{stem}.json"));
                if !on_disk.contains(&path) {
                    todo.push((path, text));
                }
            }
        }
        std::fs::create_dir_all(&folder).map_err(LibraryError::io(&folder))?;
        let mut written = Vec::new();
        for (path, text) in todo {
            std::fs::write(&path, text).map_err(LibraryError::io(&path))?;
            written.push(path);
        }
        // The marker last: a sync cut short leaves files the next sync accepts.
        let path = folder.join(MARKER_FILE);
        if old.as_ref() == Some(m) {
            return Ok(SyncReport {
                folder,
                written,
                marker_only,
            });
        }
        let tmp = folder.join(format!(".{MARKER_FILE}.tmp"));
        std::fs::write(&tmp, m.to_toml()).map_err(LibraryError::io(&tmp))?;
        std::fs::rename(&tmp, &path).map_err(LibraryError::io(&path))?;
        Ok(SyncReport {
            folder,
            written,
            marker_only,
        })
    }
}

/// One [`register_library!`](crate::register_library) entry. Built by the
/// macro; not meant to be written by hand.
#[doc(hidden)]
pub struct LibraryEntry {
    pub crate_name: &'static str,
    pub version: &'static str,
    pub files: &'static [(&'static str, &'static str)],
}

inventory::collect!(LibraryEntry);

/// Register the engine v2 chain a library crate ships (one
/// `embed_migrations!` folder), so a project's `check` and `apply` warn
/// when its synced files are of another release of the crate.
#[macro_export]
macro_rules! register_library {
    ($files:expr $(,)?) => {
        $crate::inventory::submit! {
            $crate::migrate::library::LibraryEntry {
                crate_name: ::core::env!("CARGO_PKG_NAME"),
                version: ::core::env!("CARGO_PKG_VERSION"),
                files: $files,
            }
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
        if table.starts_with(super::v2::make::FRAMEWORK_PREFIX) {
            return Self::Framework;
        }
        libraries
            .iter()
            .find(|m| m.owns(table))
            .map_or(Self::Project, Self::Library)
    }
}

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
/// binary links: its files are stale until the sync command runs.
pub(crate) fn stale_warnings(libraries: &[Marker]) -> Vec<String> {
    libraries
        .iter()
        .filter_map(|m| {
            let lib = Library::registered(&m.app)?.ok()?;
            (lib.marker != *m).then(|| {
                format!(
                    "`{}/migrations` holds {} {}, but this binary links {} {}: run its sync \
                     command and commit the files",
                    m.app, m.crate_name, m.version, lib.marker.crate_name, lib.marker.version
                )
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "library_tests.rs"]
mod tests;
