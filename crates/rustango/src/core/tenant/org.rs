//! `Org` — the registry-level tenant record.
//!
//! Lives in the **registry database** (the one configured at boot via
//! `DATABASE_URL`). Every other database the application
//! reaches is discovered through this table. Adding a tenant is
//! `INSERT INTO rustango_orgs (...)`, no config edit and no restart.
//!
//! ## Fields and what they mean
//!
//! | Field            | Purpose                                                     |
//! |------------------|-------------------------------------------------------------|
//! | `id`             | Server-assigned PK (`Auto<i64>` → `BIGSERIAL`).             |
//! | `slug`           | Globally-unique URL-safe handle (e.g. `"acme"`).            |
//! | `display_name`   | Human-friendly label for the admin UI.                      |
//! | `storage_mode`   | `"schema"` (in the registry DB) or `"database"` (dedicated).|
//! | `database_url`   | Secret reference (`vault://...`/`env://...`/literal URL).   |
//! | `schema_name`    | Per-tenant schema in `"schema"` mode (defaults to `slug`).  |
//! | `host_pattern`   | `Host` header to match (e.g. `"acme.app.com"`).             |
//! | `port`           | Incoming port to match for port-based routing.              |
//! | `path_prefix`    | URL path prefix (e.g. `"/acme"`) — opt-in, null by default. |
//! | `active`         | Soft-disable without dropping data.                         |
//! | `created_at`     | Set on insert.                                              |
//!
//! ## Notes
//!
//! * `slug` carries `#[rustango(unique)]` so the DDL writer emits the
//!   `UNIQUE` constraint inline.
//! * `storage_mode` and `backend_kind` are [`StorageMode`] and
//!   [`BackendKind`], stored as text. An unknown stored value fails the
//!   read of that row; [`Org::fetch_reporting`] skips and reports it.

use crate::sql::ExecError;
use crate::Model;

/// Registry record describing one tenant.
///
/// `#[derive(Model)]` registers it in the inventory, so any binary
/// built with the `tenancy` feature picks up the table when
/// `migrate::apply_all` walks the registry — or via
/// `make_migrations` against the registry DB.
#[derive(Model, Clone, serde::Serialize)]
#[rustango(
    table = "rustango_orgs",
    app = "tenancy",
    access = "open",
    display = "slug",
    scope = "registry",
    // Stamped on insert: the New form must not ask for it.
    admin(readonly_fields = "created_at, login_generation")
)]
#[non_exhaustive]
pub struct Org {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,

    #[rustango(max_length = 64, unique)]
    #[rustango(
        help_text = "Short unique id of the tenant, e.g. `acme`: lowercase letters, digits and `-`. It names the schema or database and the default host `acme.<apex>`, so it cannot change after creation."
    )]
    #[rustango(verbose_name = "Slug")]
    pub slug: String,

    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "The tenant's name as people read it, e.g. `Acme Inc.`. Shown in the consoles and the tenant admin."
    )]
    #[rustango(verbose_name = "Display name")]
    pub display_name: String,

    /// Where the tenant's data lives. See [`StorageMode`].
    #[rustango(text_enum, max_length = 16)]
    #[rustango(
        help_text = "`database`: the tenant has its own database. `schema`: a Postgres schema in the registry database. Set at creation; changing it does not move data."
    )]
    #[rustango(verbose_name = "Storage mode")]
    pub storage_mode: StorageMode,

    /// Backend driver for this tenant. Schema mode needs
    /// [`BackendKind::Postgres`]; see [`BackendKind::validate_storage_mode`].
    #[rustango(text_enum, max_length = 16, default = "'postgres'")]
    #[rustango(
        help_text = "The tenant database's driver: `postgres`, `mysql` or `sqlite`. Always the registry's backend. `schema` mode needs `postgres`."
    )]
    #[rustango(verbose_name = "Backend")]
    pub backend_kind: BackendKind,

    /// Secret reference resolved by `SecretsResolver` at pool-build
    /// time. For `storage_mode = "schema"` this is `None` (the
    /// registry pool is reused). For `"database"` it is the
    /// connection-URL reference (literal, env-var, or vault path).
    #[rustango(
        help_text = "Database mode only: how to reach the tenant's database. A connection URL, an `env:` reference or a vault path, resolved when the pool is built. Security: a literal URL holds the password; prefer a reference. Empty in schema mode."
    )]
    #[rustango(verbose_name = "Database URL")]
    pub database_url: Option<String>,

    /// Schema name in `"schema"` mode. `None` means "use the slug".
    #[rustango(max_length = 64)]
    #[rustango(
        help_text = "Schema mode only: the Postgres schema holding the tenant's tables. Empty means the slug."
    )]
    #[rustango(verbose_name = "Schema name")]
    pub schema_name: Option<String>,

    /// `Host` header pattern (e.g. `"acme.app.com"`). The default
    /// resolver chain matches subdomain-first, so `manage
    /// create-tenant <slug>` populates this as `"<slug>.<apex>"`
    /// where `<apex>` comes from `RUSTANGO_APEX_DOMAIN`; with
    /// `--path-prefix` and no host it stays empty.
    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "The `Host` header that routes to this tenant, e.g. `acme.app.com`: no scheme, no port. `create-tenant` sets `<slug>.<apex>` from `RUSTANGO_APEX_DOMAIN`. Extra hosts live in the tenant's host list."
    )]
    #[rustango(verbose_name = "Host")]
    pub host_pattern: Option<String>,

    /// Incoming port for port-based resolution. Niche — used for
    /// hard-isolated tenant ports in compliance scenarios.
    #[rustango(
        help_text = "Route requests that arrive on this port to the tenant, for a tenant with its own listener. Usually empty."
    )]
    #[rustango(verbose_name = "Port")]
    pub port: Option<i32>,

    /// URL path prefix (e.g. `"/acme"`). Opt-in, null by default —
    /// the headline routing mode is subdomain. Operators set this
    /// per-tenant when they need both modes (subdomain in prod,
    /// path in dev). Indexed: the apex looks it up per new first segment.
    #[rustango(max_length = 255, index)]
    #[rustango(
        help_text = "Route `/<prefix>/...` on the apex host to this tenant, e.g. `/acme`. Only the first path segment is matched. Empty by default: tenants are found by host."
    )]
    #[rustango(verbose_name = "Path prefix")]
    pub path_prefix: Option<String>,

    /// Soft-disable. Inactive orgs return 404 from the resolver
    /// without dropping their data.
    #[rustango(
        help_text = "Off: the tenant's hosts answer 404 and its users cannot sign in. Its data stays. A failed create leaves a tenant off until it is resumed."
    )]
    #[rustango(verbose_name = "Active")]
    pub active: bool,

    #[rustango(help_text = "When the row was created. Set on insert.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: chrono::DateTime<chrono::Utc>,

    /// Bumped to rotate this tenant's login password alone; part of its derivation.
    #[rustango(default = "0")]
    #[rustango(
        help_text = "Which password this tenant's own database login derives. `ensure-tenant-roles` raises it to rotate one tenant; never edit it by hand."
    )]
    #[rustango(verbose_name = "Login generation")]
    pub login_generation: i32,

    // ----- Branding.
    //
    // Per-tenant branding for the admin UI. All optional — when unset
    // the admin falls back to the static `Builder.title()/subtitle()`
    // defaults. Logo / favicon paths point inside the brand storage
    // root (configurable via `RUSTANGO_BRAND_STORAGE_DIR`); the
    // operator console serves them at `/__brand__/{slug}/{filename}`.
    /// Display name shown in the tenant admin sidebar header. When
    /// `None`, the admin falls back to `display_name`, then to the
    /// static admin title.
    #[rustango(max_length = 80)]
    #[rustango(
        help_text = "Name in the tenant admin's sidebar header. Empty falls back to the display name."
    )]
    #[rustango(verbose_name = "Brand name")]
    pub brand_name: Option<String>,

    /// Optional tagline shown below the brand name.
    #[rustango(max_length = 200)]
    #[rustango(help_text = "Short line under the brand name, e.g. `Customer portal`. Optional.")]
    #[rustango(verbose_name = "Brand tagline")]
    pub brand_tagline: Option<String>,

    /// Relative filename of the uploaded logo inside the per-org brand
    /// directory. Set by `POST /orgs/{slug}/edit/branding`. Read-only
    /// in the regular config form — uploads happen through the
    /// multipart sub-form.
    #[rustango(max_length = 120)]
    #[rustango(
        help_text = "File name of the uploaded logo in the tenant's brand folder. Set by the branding upload, not typed."
    )]
    #[rustango(verbose_name = "Logo file")]
    pub logo_path: Option<String>,

    /// Relative filename of the uploaded favicon. Same shape as
    /// `logo_path`.
    #[rustango(max_length = 120)]
    #[rustango(
        help_text = "File name of the uploaded favicon in the tenant's brand folder. Set by the branding upload, not typed."
    )]
    #[rustango(verbose_name = "Favicon file")]
    pub favicon_path: Option<String>,

    /// Hex primary color (e.g. `"#b04a2c"`). Sets the `--rg-brand`
    /// token; the shared token file derives hover and soft shades from it.
    #[rustango(max_length = 7)]
    #[rustango(
        help_text = "Accent color as hex, e.g. `#b04a2c`. Hover and soft background shades are derived from it. Empty keeps the default."
    )]
    #[rustango(verbose_name = "Primary color")]
    pub primary_color: Option<String>,

    /// Theme mode — one of `"light"`, `"dark"`, `"auto"`. `None` is
    /// treated as `"auto"` (follow `prefers-color-scheme`).
    #[rustango(max_length = 8)]
    #[rustango(
        help_text = "`light`, `dark` or `auto`. Empty means `auto`, which follows the browser's setting."
    )]
    #[rustango(verbose_name = "Theme")]
    pub theme_mode: Option<String>,
    // SSO / OpenID Connect config moved off the `Org` row: it now
    // lives in the `SsoProvider` (per-tenant) + `SharedSsoProvider`
    // (registry-wide) models, so a tenant can offer MANY providers, all
    // managed from the admin UI. See `crate::admin::sso_provider` and
    // `crate::tenancy::sso::SharedSsoProvider`.
}

/// The password in a literal `database_url` is masked.
impl std::fmt::Debug for Org {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Org")
            .field("id", &self.id)
            .field("slug", &self.slug)
            .field("display_name", &self.display_name)
            .field("storage_mode", &self.storage_mode)
            .field("backend_kind", &self.backend_kind)
            .field("database_url", &redacted_url(self.database_url.as_deref()))
            .field("schema_name", &self.schema_name)
            .field("host_pattern", &self.host_pattern)
            .field("port", &self.port)
            .field("path_prefix", &self.path_prefix)
            .field("active", &self.active)
            .field("created_at", &self.created_at)
            .field("login_generation", &self.login_generation)
            .field("brand_name", &self.brand_name)
            .field("brand_tagline", &self.brand_tagline)
            .field("logo_path", &self.logo_path)
            .field("favicon_path", &self.favicon_path)
            .field("primary_color", &self.primary_color)
            .field("theme_mode", &self.theme_mode)
            .finish()
    }
}

/// A `database_url` for `{:?}`: a literal URL's password masked, a
/// secret reference as is.
pub(crate) fn redacted_url(url: Option<&str>) -> Option<String> {
    url.map(crate::sql::connect_diagnosis::redact)
}

impl Org {
    /// An unsaved active database-mode `postgres` tenant named `slug`; every
    /// optional field empty. Build with this and assign the fields you need.
    #[must_use]
    pub fn new(slug: impl Into<String>) -> Self {
        let slug = slug.into();
        Self {
            id: crate::sql::Auto::Unset,
            display_name: slug.clone(),
            slug,
            storage_mode: StorageMode::Database,
            backend_kind: BackendKind::Postgres,
            database_url: None,
            schema_name: None,
            host_pattern: None,
            port: None,
            path_prefix: None,
            active: true,
            created_at: chrono::Utc::now(),
            login_generation: 0,
            brand_name: None,
            brand_tagline: None,
            logo_path: None,
            favicon_path: None,
            primary_color: None,
            theme_mode: None,
        }
    }

    /// The schema a schema-mode tenant lives in: `schema_name`, else the slug.
    pub(crate) fn effective_schema(&self) -> &str {
        effective_schema(self.schema_name.as_deref(), &self.slug)
    }

    /// [`Self::effective_schema`] for a schema-mode tenant; `None` otherwise.
    pub(crate) fn own_schema(&self) -> Option<&str> {
        (self.storage_mode == StorageMode::Schema).then(|| self.effective_schema())
    }

    /// The name people see: `display_name`, else the slug.
    #[must_use]
    pub fn display_label(&self) -> &str {
        let name = self.display_name.trim();
        if name.is_empty() {
            &self.slug
        } else {
            name
        }
    }

    /// The brand people see: `brand_name`, else [`Self::display_label`].
    #[must_use]
    pub fn brand_label(&self) -> &str {
        self.brand_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.display_label())
    }
}

/// A `rustango_orgs` cell whose stored text no variant reads (or, from
/// [`Org::check_stored_values`], an alias). Sweeps skip such a row and report it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BadOrgRow {
    /// The row's primary key.
    pub id: i64,
    /// The row's slug.
    pub slug: String,
    /// `storage_mode` or `backend_kind`.
    pub column: &'static str,
    /// The stored text, cut to 64 bytes with control characters escaped.
    pub value: String,
}

impl std::fmt::Display for BadOrgRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tenant `{}` cannot be read: its {} holds `{}`; `manage check-tenants` lists it \
             and `manage repair-tenant` fixes it",
            self.slug, self.column, self.value
        )
    }
}

/// [`Org::check_stored_values`]: rows to fix, and rows still on an alias.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StoredValueCheck {
    /// Cells no variant reads; the row fails every read until fixed.
    pub bad: Vec<BadOrgRow>,
    /// Cells on an older spelling such as `pg`; they read fine.
    pub aliases: Vec<BadOrgRow>,
}

impl Org {
    /// Whether `self` and `other` keep their tables in the same place.
    #[cfg(any(feature = "jobs-postgres", feature = "mcp"))]
    pub(crate) fn same_storage(&self, other: &Org) -> bool {
        self.storage_mode == other.storage_mode
            && self.database_url == other.database_url
            && self.schema_name == other.schema_name
    }

    /// The tenant named `slug`.
    pub(crate) async fn by_slug(
        registry: &crate::sql::Pool,
        slug: &str,
    ) -> Result<Option<Org>, ExecError> {
        use crate::core::Column as _;
        Org::objects()
            .where_(Org::slug.eq(slug.to_owned()))
            .first(registry)
            .await
    }

    /// Fetch `qs`, skipping rows whose storage mode or backend no variant
    /// reads, and return those rows too. One query when every row reads.
    ///
    /// # Errors
    /// Driver failures; a row turning bad between the two reads.
    pub async fn fetch_reporting(
        qs: crate::query::QuerySet<Org>,
        pool: &crate::sql::Pool,
    ) -> Result<(Vec<Org>, Vec<BadOrgRow>), ExecError> {
        use crate::core::Column as _;
        use crate::sql::FetcherPool as _;
        match qs.clone().fetch(pool).await {
            Err(e) if e.is_row_decode() => {}
            other => return other.map(|orgs| (orgs, Vec::new())),
        }
        let bad = scan_stored_values(qs.clone(), pool).await?.bad;
        for row in &bad {
            tracing::error!(target: "rustango::tenancy", id = row.id, "{row}");
        }
        let mut ids: Vec<i64> = bad.iter().map(|b| b.id).collect();
        ids.dedup();
        let orgs = qs.where_(Org::id.not_in(ids)).fetch(pool).await?;
        Ok((orgs, bad))
    }

    /// Every row's stored storage mode and backend, read as raw text: the
    /// cells no variant reads, and the cells on an alias.
    ///
    /// # Errors
    /// Driver failures.
    pub async fn check_stored_values(
        pool: &crate::sql::Pool,
    ) -> Result<StoredValueCheck, ExecError> {
        scan_stored_values(Org::objects(), pool).await
    }
}

/// `qs`'s storage mode and backend cells, read as text so a bad row decodes.
async fn scan_stored_values(
    qs: crate::query::QuerySet<Org>,
    pool: &crate::sql::Pool,
) -> Result<StoredValueCheck, ExecError> {
    use crate::core::SqlValue;
    let rows = qs
        .order_by(&[("id", false)])
        .values_list(&["id", "slug", "storage_mode", "backend_kind"])
        .fetch(pool)
        .await?;
    let mut out = StoredValueCheck::default();
    for row in rows {
        let [id, SqlValue::String(slug), mode, backend] = row.as_slice() else {
            continue;
        };
        let id = match id {
            SqlValue::I64(n) => *n,
            SqlValue::I32(n) => i64::from(*n),
            _ => continue,
        };
        let cells = [
            ("storage_mode", stored_value::<StorageMode>(mode)),
            ("backend_kind", stored_value::<BackendKind>(backend)),
        ];
        for (column, found) in cells {
            let Some((value, alias)) = found else {
                continue;
            };
            let row = BadOrgRow {
                id,
                slug: slug.clone(),
                column,
                value,
            };
            if alias {
                out.aliases.push(row);
            } else {
                out.bad.push(row);
            }
        }
    }
    Ok(out)
}

/// `Some((shown text, is_alias))` for a cell that is not a stored name.
fn stored_value<E: crate::core::TextEnum>(cell: &crate::core::SqlValue) -> Option<(String, bool)> {
    use crate::core::SqlValue;
    let text = match cell {
        SqlValue::String(s) => s.as_str(),
        SqlValue::Null => "",
        other => return Some((format!("{other:?}"), false)),
    };
    match E::from_db(text) {
        Err(e) => Some((e.value, false)),
        Ok(_) if crate::core::text_enum::is_alias::<E>(text) => Some((text.to_owned(), true)),
        Ok(_) => None,
    }
}

/// The one home of the "`schema_name`, else the slug" rule.
pub(crate) fn effective_schema<'a>(schema_name: Option<&'a str>, slug: &'a str) -> &'a str {
    schema_name.unwrap_or(slug)
}

/// Where a tenant's data lives: [`Org::storage_mode`], stored as text.
///
/// ```
/// use rustango::core::TextEnum as _;
/// use rustango::core::tenant::StorageMode;
/// assert_eq!(StorageMode::Schema.as_str(), "schema");
/// assert_eq!(StorageMode::Database.as_str(), "database");
/// assert_eq!(StorageMode::from_db("schema").unwrap(), StorageMode::Schema);
/// assert!(StorageMode::from_db("Schema").is_err());
///
/// use rustango::core::Column as _;
/// use rustango::core::tenant::Org;
/// let _ = Org::storage_mode.eq(StorageMode::Schema);
/// assert!(Org::new("acme").storage_mode == StorageMode::Database);
/// ```
///
/// The field is no string, in a filter or a comparison:
///
/// ```compile_fail
/// use rustango::core::Column as _;
/// let _ = rustango::core::tenant::Org::storage_mode.eq("schema");
/// ```
///
/// ```compile_fail
/// let _ = rustango::core::tenant::Org::new("acme").storage_mode == "schema";
/// ```
#[derive(crate::TextEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StorageMode {
    /// Tenant data lives in a dedicated schema in the **registry**
    /// Postgres database. Cheap (one connection pool for all
    /// tenants), good for small/medium tenant counts.
    Schema,
    /// Tenant data lives in a fully separate Postgres database
    /// (possibly on a different server). Strong isolation,
    /// per-tenant pools.
    Database,
}

/// Backend driver for a tenant's storage: [`Org::backend_kind`], stored as
/// text. Reads also accept `pg`, `postgresql`, `mariadb` and `sqlite3`.
///
/// **Storage-mode constraint:** `StorageMode::Schema` is only valid
/// for `BackendKind::Postgres`. MySQL "schema" ≡ "database" with
/// different transaction semantics; SQLite has no namespaces at all.
/// [`Self::validate_storage_mode`] enforces this — the operator
/// console and the `manage create-tenant` CLI call it before persisting.
///
/// ```
/// use rustango::core::TextEnum as _;
/// use rustango::core::tenant::{BackendKind, StorageMode};
/// assert_eq!(BackendKind::Postgres.as_str(), "postgres");
/// assert_eq!("pg".parse::<BackendKind>().unwrap(), BackendKind::Postgres);
/// assert!(BackendKind::Postgres.validate_storage_mode(StorageMode::Schema).is_ok());
/// assert!(BackendKind::Sqlite.validate_storage_mode(StorageMode::Schema).is_err());
/// assert!(BackendKind::MySql.validate_storage_mode(StorageMode::Database).is_ok());
/// ```
#[derive(crate::TextEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[text_enum(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BackendKind {
    /// Postgres — the default. Supports schema-mode + database-mode.
    #[default]
    #[text_enum(alias = "pg", alias = "postgresql")]
    Postgres,
    /// MySQL — database-mode only (schema-mode rejected at validation time).
    #[text_enum(rename = "mysql", alias = "mariadb", label = "MySQL")]
    MySql,
    /// SQLite — database-mode only. Each tenant gets its own file.
    #[text_enum(alias = "sqlite3", label = "SQLite")]
    Sqlite,
}

impl BackendKind {
    /// The backend a URL's scheme selects, read as `Pool::connect` reads
    /// it: no `pg://` or `sqlite3://` aliases, which it refuses.
    #[must_use]
    pub fn of_url(url: &str) -> Option<Self> {
        use crate::sql::DialectKind;
        crate::sql::scheme_kind(url).map(|kind| match kind {
            DialectKind::Postgres => Self::Postgres,
            DialectKind::Mysql => Self::MySql,
            DialectKind::Sqlite => Self::Sqlite,
        })
    }

    /// The dialect this backend's SQL is written in.
    pub(crate) fn dialect(self) -> &'static dyn crate::sql::Dialect {
        match self {
            Self::Postgres => &crate::sql::Postgres,
            Self::MySql => &crate::sql::MySql,
            Self::Sqlite => &crate::sql::Sqlite,
        }
    }

    /// The backend `pool` runs on.
    #[must_use]
    pub fn of(pool: &crate::sql::Pool) -> Self {
        match pool {
            #[cfg(feature = "postgres")]
            crate::sql::Pool::Postgres(_) => Self::Postgres,
            #[cfg(feature = "mysql")]
            crate::sql::Pool::Mysql(_) => Self::MySql,
            #[cfg(feature = "sqlite")]
            crate::sql::Pool::Sqlite(_) => Self::Sqlite,
        }
    }

    /// Validate the `(storage_mode, backend_kind)` pair. Returns
    /// `Err` with a human-readable explanation when the
    /// combination isn't supported.
    ///
    /// The only currently-disallowed combination is
    /// `Schema + (MySql | Sqlite)` — see the type-level comment on
    /// [`Self`] for rationale. All other pairs are permitted.
    ///
    /// # Errors
    /// `Err(&'static str)` on an unsupported combination.
    pub const fn validate_storage_mode(self, mode: StorageMode) -> Result<(), &'static str> {
        match (self, mode) {
            (Self::Postgres, _) => Ok(()),
            (_, StorageMode::Database) => Ok(()),
            (Self::MySql, StorageMode::Schema) => {
                Err("MySQL does not support schema mode — choose the database storage mode")
            }
            (Self::Sqlite, StorageMode::Schema) => Err(
                "SQLite does not support schema mode — choose the database storage mode, \
                 which gives each tenant its own file",
            ),
        }
    }
}

/// A cheap fingerprint of `rustango_orgs`, used to notice a change made
/// by **another process**.
///
/// The base-host resolution cache is per-process, so without this a
/// tenant created or suspended on one pod would keep resolving the old
/// way on every other pod until their entries aged out. Each pod re-reads
/// this periodically and drops its cache when it moves, which bounds
/// cross-pod convergence at the poll interval instead of the cache TTL.
///
/// Clock-free by design, for the same two reasons the sibling
/// `rustango_org_hosts` fingerprint is: an `auto_now` column takes its
/// value from the database clock on INSERT but the writing process's
/// clock on UPDATE, so a lagging pod can write a timestamp older than
/// the current max and the change never propagates — and adding a
/// `NOT NULL` column with a non-constant default is rejected outright by
/// SQLite on any table that already has rows.
///
/// | mutation | what moves |
/// |---|---|
/// | tenant created | `count`, `max_id`, `active`, `active_id_sum` |
/// | tenant suspended (`active = false`) | `active`, `active_id_sum` |
/// | tenant hard-deleted | `count`, `active_id_sum` |
/// | login generation bumped | `login_generation_sum` |
///
/// **What it does not catch:** an in-place field edit that changes
/// neither the row count nor the active set — rotating `database_url`,
/// renaming `host_pattern`. Those converge on the cache TTL instead.
/// That is a deliberate trade: the alternative is a per-row checksum on
/// the hot path, and the events that need to be fast (create, suspend)
/// are exactly the ones these terms cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OrgGeneration {
    /// Total rows — moves on create and hard-delete.
    pub count: i64,
    /// Rows with `active = true` — moves on suspend/reactivate, which
    /// changes neither `count` nor `max_id`.
    pub active: i64,
    /// Largest row id — distinguishes a create-plus-delete inside one
    /// interval, which leaves `count` unchanged.
    pub max_id: i64,
    /// Sum of the ids of the active rows — identifies *which* tenants
    /// are live, not just how many, so suspending one while
    /// reactivating another in the same interval still moves it.
    pub active_id_sum: i64,
    /// Sum of `login_generation`, which only goes up: a one-tenant login
    /// rotation reaches every pod's pools.
    pub login_generation_sum: i64,
}

/// Read the [`OrgGeneration`] fingerprint — one aggregate query, four
/// scalars, no rows decoded.
///
/// # Errors
/// Driver / query failures.
pub(crate) async fn generation(registry: &crate::sql::Pool) -> Result<OrgGeneration, ExecError> {
    use crate::core::aggregates::{count_all, max, sum};
    use crate::core::{AggregateQuery, Column as _, Model as _, WhereExpr};
    use crate::sql::fetch_aggregate_pool;

    let q = AggregateQuery {
        model: Org::SCHEMA,
        joins: Vec::new(),
        where_clause: WhereExpr::And(Vec::new()),
        group_by: Vec::new(),
        group_by_exprs: Vec::new(),
        aggregates: vec![
            ("n".into(), count_all().into()),
            (
                "n_on".into(),
                count_all().filter(Org::active.eq(true)).into(),
            ),
            ("max_id".into(), max("id").into()),
            (
                "on_id_sum".into(),
                sum("id").filter(Org::active.eq(true)).into(),
            ),
            ("gen_sum".into(), sum("login_generation").into()),
        ],
        aliases: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source: None,
    };
    // Every term is NULL-able on an empty table (`MAX` / `SUM` of no
    // rows), so each decodes as `Option` and folds to 0 — an empty
    // registry fingerprints stably rather than erroring.
    type Row = (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    );
    let rows: Vec<Row> = fetch_aggregate_pool(&q, registry).await?;
    let (n, n_on, max_id, on_id_sum, gen_sum) = rows.into_iter().next().unwrap_or_default();
    Ok(OrgGeneration {
        count: n.unwrap_or(0),
        active: n_on.unwrap_or(0),
        max_id: max_id.unwrap_or(0),
        active_id_sum: on_id_sum.unwrap_or(0),
        login_generation_sum: gen_sum.unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::TextEnum;

    #[test]
    fn org_debug_masks_the_database_password() {
        let mut org = Org::new("acme");
        org.id = rustango::Auto::Set(1);
        org.database_url = Some("postgres://u:db-pw-123@h/acme".into());
        let s = format!("{org:?}");
        assert!(s.contains("acme") && !s.contains("db-pw-123"), "{s}");
    }

    #[test]
    fn labels_fall_back_to_the_slug() {
        let mut org = crate::testkit::org_with(|o| {
            o.slug = "shufoundation".into();
            o.display_name = "Sandhill University Foundation".into();
        });
        assert_eq!(org.display_label(), "Sandhill University Foundation");
        assert_eq!(org.brand_label(), "Sandhill University Foundation");
        org.brand_name = Some("SHU".into());
        assert_eq!(org.brand_label(), "SHU");
        org.display_name = " ".into();
        org.brand_name = Some(String::new());
        assert_eq!(org.display_label(), "shufoundation");
        assert_eq!(org.brand_label(), "shufoundation");
    }

    /// The stored names stay the strings the hand-written `as_str` wrote.
    #[test]
    fn stored_names_are_unchanged() {
        fn names<E: TextEnum>() -> Vec<&'static str> {
            E::VARIANTS.iter().map(|(_, s, _)| *s).collect()
        }
        assert_eq!(names::<StorageMode>(), ["schema", "database"]);
        assert_eq!(names::<BackendKind>(), ["postgres", "mysql", "sqlite"]);
        assert_eq!(BackendKind::MySql.to_string(), "mysql");
        assert_eq!(
            serde_json::to_value(BackendKind::MySql).unwrap(),
            serde_json::json!("mysql")
        );
        let back: BackendKind = serde_json::from_value(serde_json::json!("sqlite")).unwrap();
        assert_eq!(back, BackendKind::Sqlite);
    }

    /// The two columns as they were declared when they were `String`s.
    #[derive(crate::Model)]
    #[rustango(table = "org_old_shape", managed = false)]
    pub struct OldShape {
        #[rustango(primary_key)]
        pub id: crate::sql::Auto<i64>,
        #[rustango(max_length = 16)]
        pub storage_mode: String,
        #[rustango(max_length = 16, default = "'postgres'")]
        pub backend_kind: String,
    }

    /// The enum columns snapshot exactly as the `String` ones did, so no
    /// migration is generated for them.
    #[test]
    fn enum_columns_snapshot_as_before() {
        use crate::core::Model as _;
        use crate::migrate::SchemaSnapshot;
        let field = |schema, column: &str| {
            let snap = SchemaSnapshot::from_models_forced(&[schema]);
            let f = snap.tables[0]
                .fields
                .iter()
                .find(|f| f.column == column)
                .cloned()
                .expect("column");
            serde_json::to_string(&f).unwrap()
        };
        for column in ["storage_mode", "backend_kind"] {
            assert_eq!(field(Org::SCHEMA, column), field(OldShape::SCHEMA, column));
        }
    }

    #[test]
    fn from_db_accepts_aliases() {
        for (s, want) in [
            ("postgres", BackendKind::Postgres),
            ("postgresql", BackendKind::Postgres),
            ("pg", BackendKind::Postgres),
            ("mysql", BackendKind::MySql),
            ("mariadb", BackendKind::MySql),
            ("sqlite", BackendKind::Sqlite),
            ("sqlite3", BackendKind::Sqlite),
        ] {
            assert_eq!(BackendKind::from_db(s).unwrap(), want, "{s}");
            assert_eq!(s.parse::<BackendKind>().unwrap(), want, "{s}");
        }
        // Writes stay canonical.
        assert_eq!(BackendKind::from_db("pg").unwrap().as_str(), "postgres");
    }

    #[test]
    fn from_db_rejects_unknown() {
        assert!(BackendKind::from_db("oracle").is_err());
        assert!(BackendKind::from_db("").is_err());
        assert!(BackendKind::from_db("Postgres").is_err());
        assert_eq!(
            StorageMode::from_db("shard").unwrap_err().to_string(),
            "unknown value `shard` for StorageMode; expected one of `schema`, `database`"
        );
    }

    #[test]
    fn validate_storage_mode_postgres_accepts_both() {
        assert!(BackendKind::Postgres
            .validate_storage_mode(StorageMode::Schema)
            .is_ok());
        assert!(BackendKind::Postgres
            .validate_storage_mode(StorageMode::Database)
            .is_ok());
    }

    #[test]
    fn validate_storage_mode_mysql_rejects_schema() {
        let err = BackendKind::MySql
            .validate_storage_mode(StorageMode::Schema)
            .unwrap_err();
        assert!(err.contains("MySQL"));
        assert_operator_facing(err);
    }

    /// Shown in the console, so no wire value or CLI flag.
    fn assert_operator_facing(msg: &str) {
        assert!(!msg.contains("storage_mode="), "wire value: {msg}");
        assert!(!msg.contains("--"), "CLI flag: {msg}");
        assert!(msg.contains("database storage mode"), "{msg}");
    }

    #[test]
    fn validate_storage_mode_sqlite_rejects_schema() {
        let err = BackendKind::Sqlite
            .validate_storage_mode(StorageMode::Schema)
            .unwrap_err();
        assert!(err.contains("SQLite"));
        assert_operator_facing(err);
    }

    #[test]
    fn non_postgres_accepts_database_mode() {
        assert!(BackendKind::MySql
            .validate_storage_mode(StorageMode::Database)
            .is_ok());
        assert!(BackendKind::Sqlite
            .validate_storage_mode(StorageMode::Database)
            .is_ok());
    }

    #[test]
    fn default_is_postgres() {
        assert_eq!(BackendKind::default(), BackendKind::Postgres);
    }
}

/// Moved from an integration test when the fingerprint went crate-private.
#[cfg(all(test, feature = "sqlite", feature = "tenancy"))]
mod generation_tests {
    use super::generation;
    use crate::sql::{sqlx, Pool};

    async fn registry() -> (Pool, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("reg.db").display());
        let pool = Pool::connect(&url).await.expect("sqlite");
        crate::testkit::migrate_framework(&pool)
            .await
            .expect("framework tables");
        (pool, dir)
    }

    async fn add_org(pool: &Pool, slug: &str, host: &str) {
        let mut org = crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::Unset;
            o.slug = slug.into();
            o.display_name = slug.into();
            o.storage_mode = super::StorageMode::Database;
            o.backend_kind = super::BackendKind::Sqlite;
            o.database_url = Some("sqlite::memory:".into());
            o.host_pattern = Some(host.into());
        });
        org.insert(pool).await.expect("insert org");
    }

    /// Suspension is the sharpest staleness risk — `manage drop-tenant`
    /// soft-deletes with `active = false`, and a suspended tenant must stop
    /// serving. `active` is a term in the fingerprint precisely so this
    /// converges across pods on the poll interval rather than the TTL.
    #[tokio::test]
    async fn suspending_a_tenant_moves_the_fingerprint() {
        let (pool, _dir) = registry().await;
        add_org(&pool, "acme", "acme.app.test").await;

        let before = generation(&pool).await.expect("generation");

        let sq = pool.as_sqlite().expect("sqlite-only test");
        sqlx::query("UPDATE rustango_orgs SET active = 0 WHERE slug = 'acme'")
            .execute(sq)
            .await
            .expect("suspend");

        let after = generation(&pool).await.expect("generation");

        assert_eq!(
            (after.count, after.max_id),
            (before.count, before.max_id),
            "precondition: a suspend moves neither count nor max_id — that is \
             why the active terms exist"
        );
        assert_ne!(
            after, before,
            "a suspend must move the fingerprint, or other pods keep serving \
             a tenant that has been shut off"
        );
    }

    /// A one-tenant login rotation changes no count or id; other pods
    /// must still drop the pool on the old password.
    #[tokio::test]
    async fn a_login_generation_bump_moves_the_fingerprint() {
        let (pool, _dir) = registry().await;
        add_org(&pool, "acme", "acme.app.test").await;
        let before = generation(&pool).await.expect("generation");
        let sq = pool.as_sqlite().expect("sqlite-only test");
        sqlx::query("UPDATE rustango_orgs SET login_generation = 1 WHERE slug = 'acme'")
            .execute(sq)
            .await
            .expect("bump");
        assert_ne!(generation(&pool).await.expect("generation"), before);
    }

    /// Two opposite toggles in one interval must not cancel: suspend one
    /// tenant and reactivate another and the *count* of active rows is
    /// unchanged. `active_id_sum` is what distinguishes which are live.
    #[tokio::test]
    async fn compensating_suspends_still_move_the_fingerprint() {
        let (pool, _dir) = registry().await;
        add_org(&pool, "aaa", "aaa.app.test").await;
        add_org(&pool, "bbb", "bbb.app.test").await;

        let sq = pool.as_sqlite().expect("sqlite-only test");
        sqlx::query("UPDATE rustango_orgs SET active = 0 WHERE slug = 'bbb'")
            .execute(sq)
            .await
            .expect("suspend bbb");

        let before = generation(&pool).await.expect("generation");

        // The swap: aaa off, bbb on.
        sqlx::query("UPDATE rustango_orgs SET active = 0 WHERE slug = 'aaa'")
            .execute(sq)
            .await
            .expect("suspend aaa");
        sqlx::query("UPDATE rustango_orgs SET active = 1 WHERE slug = 'bbb'")
            .execute(sq)
            .await
            .expect("reactivate bbb");

        let after = generation(&pool).await.expect("generation");

        assert_eq!(
            (after.count, after.active, after.max_id),
            (before.count, before.active, before.max_id),
            "precondition: count / active / max_id are all unchanged by the swap"
        );
        assert_ne!(after, before, "active_id_sum must catch the swap");
    }
}
