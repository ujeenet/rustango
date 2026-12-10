//! Per-tenant names for `#[rustango(schema = "…")]`.
//!
//! A model's `schema` is a logical name. With no rule installed it is
//! also the physical name, as before. With a rule (`[tenancy.schema_aliases]`)
//! the physical name depends on the database the query runs on: the rule
//! matches that database's name (a Postgres schema-mode tenant: its
//! schema) and renders one physical name per logical one.
//!
//! The names travel with the connection target, never with a guess:
//!
//! - a [`Pool`], and the [`PoolTx`](super::PoolTx) / [`PoolConn`](super::PoolConn)
//!   taken from it, name their own database, so their queries resolve
//!   from it;
//! - a bare driver connection names nothing, so its queries use the
//!   task's tenant ([`with_schema_names`], set for tenant requests,
//!   `tenancy::with_tenant`, jobs and migrations), and with none the
//!   no-tenant rule (`on_no_match`).
//!
//! [`tenant_schema`] gives raw SQL the same answer, and
//! [`tenant_schema_on`] asks the server which database a bare
//! connection is on.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use super::Pool;

/// Why a physical name could not be given.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SchemaAliasError(String);

impl SchemaAliasError {
    pub(crate) fn new(why: impl Into<String>) -> Self {
        Self(why.into())
    }
}

/// What a tenant database name that the rule does not match gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnNoMatch {
    /// Refuse every query on an aliased model. The default.
    #[default]
    Error,
    /// Use the logical names as they are.
    Logical,
}

impl OnNoMatch {
    /// `"error"` or `"logical"`.
    ///
    /// # Errors
    /// Any other value.
    pub fn parse(s: &str) -> Result<Self, SchemaAliasError> {
        match s {
            "error" => Ok(Self::Error),
            "logical" => Ok(Self::Logical),
            other => Err(SchemaAliasError::new(format!(
                "[tenancy.schema_aliases] on_no_match = \"{other}\": use \"error\" or \"logical\""
            ))),
        }
    }
}

/// The physical names for one database, resolved once.
///
/// Cheap to clone. [`SchemaNames::physical`] maps a logical name.
#[derive(Debug, Clone)]
pub struct SchemaNames(Inner);

#[derive(Debug, Clone)]
enum Inner {
    /// No rule, or no match with `on_no_match = "logical"`.
    Logical,
    /// The rule matched `tenant`.
    Mapped(Arc<Mapped>),
    /// Every aliased name is refused, with this reason.
    Refused(Arc<str>),
}

#[derive(Debug)]
struct Mapped {
    tenant: String,
    names: BTreeMap<String, String>,
}

impl SchemaNames {
    /// Logical names used as they are: the behaviour with no rule.
    #[must_use]
    pub fn logical() -> Self {
        Self(Inner::Logical)
    }

    pub(crate) fn refused(why: impl Into<String>) -> Self {
        Self(Inner::Refused(Arc::from(why.into())))
    }

    /// Names given by hand: `tenant`'s logical to physical map. For tests
    /// and for code that resolves names itself.
    ///
    /// # Errors
    /// A physical name that is not an identifier.
    pub fn mapped<I, K, V>(tenant: impl Into<String>, names: I) -> Result<Self, SchemaAliasError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut out = BTreeMap::new();
        for (k, v) in names {
            let (k, v) = (k.into(), v.into());
            check_identifier(&v, "physical name")?;
            out.insert(k, v);
        }
        Ok(Self(Inner::Mapped(Arc::new(Mapped {
            tenant: tenant.into(),
            names: out,
        }))))
    }

    /// The physical name for `logical`.
    ///
    /// # Errors
    /// The names were refused (no tenant, or no match under
    /// `on_no_match = "error"`), or the rule's map has no `logical`.
    pub fn physical<'a>(&'a self, logical: &'a str) -> Result<&'a str, SchemaAliasError> {
        match &self.0 {
            Inner::Logical => Ok(logical),
            Inner::Mapped(m) => m.names.get(logical).map(String::as_str).ok_or_else(|| {
                SchemaAliasError::new(format!(
                    "schema `{logical}` has no entry in [tenancy.schema_aliases.map] \
                     (tenant database `{}`)",
                    m.tenant
                ))
            }),
            Inner::Refused(why) => Err(SchemaAliasError::new(format!(
                "cannot name schema `{logical}`: {why}"
            ))),
        }
    }

    /// The tenant database (or schema) the rule matched, if it did.
    #[must_use]
    pub fn tenant(&self) -> Option<&str> {
        match &self.0 {
            Inner::Mapped(m) => Some(&m.tenant),
            _ => None,
        }
    }

    /// `true` when the rule matched and names are mapped.
    #[must_use]
    pub fn is_mapped(&self) -> bool {
        matches!(self.0, Inner::Mapped(_))
    }

    /// Why the names are refused, if they are.
    #[must_use]
    pub fn refusal(&self) -> Option<&str> {
        match &self.0 {
            Inner::Refused(why) => Some(why),
            _ => None,
        }
    }

    /// Every `(logical, physical)` pair, sorted by logical name. Empty
    /// unless the rule matched.
    #[must_use]
    pub fn pairs(&self) -> Vec<(&str, &str)> {
        match &self.0 {
            Inner::Mapped(m) => m
                .names
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The physical names other than the tenant's own database, sorted
    /// and without repeats: the sibling databases (or schemas).
    #[must_use]
    pub fn siblings(&self) -> Vec<&str> {
        let Inner::Mapped(m) = &self.0 else {
            return Vec::new();
        };
        let mut out: Vec<&str> = m
            .names
            .values()
            .map(String::as_str)
            .filter(|p| *p != m.tenant)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// `[A-Za-z_][A-Za-z0-9_]*`, at most 63 bytes (the Postgres limit).
pub(crate) fn check_identifier(name: &str, what: &str) -> Result<(), SchemaAliasError> {
    let mut bytes = name.bytes();
    let ok = name.len() <= 63
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(SchemaAliasError::new(format!(
            "{what} `{name}` is not a valid identifier ([A-Za-z_][A-Za-z0-9_]*, at most 63 bytes)"
        )))
    }
}

// ---------------------------------------------------------------- the rule

/// One part of a map template.
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(String),
    Capture(String),
}

/// The rule from `[tenancy.schema_aliases]`: a regex on the tenant's
/// database name and one template per logical name.
///
/// ```
/// use rustango::sql::{OnNoMatch, SchemaAliasRule};
///
/// let rule = SchemaAliasRule::new(
///     r"^(?P<prefix>deep_[0-9a-f]{12})_web$",
///     OnNoMatch::Error,
///     [("data_warehouse", "{prefix}_dw")],
/// )
/// .unwrap();
/// let names = rule.resolve("deep_0123456789ab_web");
/// assert_eq!(names.physical("data_warehouse").unwrap(), "deep_0123456789ab_dw");
/// ```
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone)]
pub struct SchemaAliasRule {
    pattern: regex::Regex,
    on_no_match: OnNoMatch,
    map: BTreeMap<String, Vec<Part>>,
}

#[cfg(feature = "tenancy")]
impl SchemaAliasRule {
    /// Build and check a rule: the regex compiles, every `{name}` in a
    /// template is a named capture of it, and the logical names and the
    /// template text are identifier characters.
    ///
    /// # Errors
    /// The first problem found, naming the key.
    pub fn new<I, K, V>(
        pattern: &str,
        on_no_match: OnNoMatch,
        map: I,
    ) -> Result<Self, SchemaAliasError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let regex = regex::Regex::new(pattern).map_err(|e| {
            SchemaAliasError::new(format!(
                "[tenancy.schema_aliases] pattern does not compile: {e}"
            ))
        })?;
        let captures: Vec<&str> = regex.capture_names().flatten().collect();
        let mut out = BTreeMap::new();
        for (logical, template) in map {
            let (logical, template) = (logical.into(), template.into());
            check_identifier(&logical, "[tenancy.schema_aliases.map] key")?;
            let parts = parse_template(&logical, &template)?;
            for p in &parts {
                match p {
                    Part::Capture(c) if !captures.contains(&c.as_str()) => {
                        return Err(SchemaAliasError::new(format!(
                            "[tenancy.schema_aliases.map] {logical} = \"{template}\": `{{{c}}}` \
                             is not a named capture of the pattern (it has: {})",
                            if captures.is_empty() {
                                "none".to_owned()
                            } else {
                                captures.join(", ")
                            }
                        )));
                    }
                    _ => {}
                }
            }
            if parts.is_empty() {
                return Err(SchemaAliasError::new(format!(
                    "[tenancy.schema_aliases.map] {logical} is empty"
                )));
            }
            out.insert(logical, parts);
        }
        Ok(Self {
            pattern: regex,
            on_no_match,
            map: out,
        })
    }

    /// The names for a tenant whose database (Postgres schema mode: its
    /// schema) is `tenant`.
    #[must_use]
    pub fn resolve(&self, tenant: &str) -> SchemaNames {
        let Some(caps) = self.pattern.captures(tenant) else {
            return match self.on_no_match {
                OnNoMatch::Logical => SchemaNames::logical(),
                OnNoMatch::Error => SchemaNames::refused(format!(
                    "database `{tenant}` does not match [tenancy.schema_aliases] pattern `{}`",
                    self.pattern.as_str()
                )),
            };
        };
        let mut names = BTreeMap::new();
        for (logical, parts) in &self.map {
            let mut physical = String::new();
            for p in parts {
                match p {
                    Part::Text(t) => physical.push_str(t),
                    Part::Capture(c) => {
                        physical.push_str(caps.name(c).map_or("", |m| m.as_str()));
                    }
                }
            }
            if let Err(e) = check_identifier(&physical, "physical name") {
                return SchemaNames::refused(format!(
                    "[tenancy.schema_aliases.map] {logical} renders `{physical}` for database \
                     `{tenant}`: {e}"
                ));
            }
            names.insert(logical.clone(), physical);
        }
        SchemaNames(Inner::Mapped(Arc::new(Mapped {
            tenant: tenant.to_owned(),
            names,
        })))
    }

    /// The names with no tenant (the registry, the apex, a CLI verb):
    /// `on_no_match` decides.
    #[must_use]
    pub fn no_tenant(&self) -> SchemaNames {
        match self.on_no_match {
            OnNoMatch::Logical => SchemaNames::logical(),
            OnNoMatch::Error => SchemaNames::refused(
                "no tenant database is known here, and [tenancy.schema_aliases] \
                 on_no_match = \"error\"",
            ),
        }
    }

    /// `true` when `name` matches the pattern.
    #[must_use]
    pub fn matches(&self, name: &str) -> bool {
        self.pattern.is_match(name)
    }

    /// The logical names the map holds.
    pub fn logical_names(&self) -> impl Iterator<Item = &str> {
        self.map.keys().map(String::as_str)
    }

    /// Every model's `schema` must be in the map: a missing one is an
    /// error at boot rather than on the first query.
    ///
    /// # Errors
    /// The models whose logical name the map lacks.
    pub fn check_models(&self) -> Result<(), SchemaAliasError> {
        let mut missing: Vec<String> = crate::core::inventory::iter::<crate::core::ModelEntry>
            .into_iter()
            .filter_map(|e| {
                let s = e.schema.table_schema?;
                (!self.map.contains_key(s)).then(|| format!("{} (schema `{s}`)", e.schema.name))
            })
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        missing.sort();
        missing.dedup();
        Err(SchemaAliasError::new(format!(
            "[tenancy.schema_aliases.map] has no entry for: {}",
            missing.join(", ")
        )))
    }
}

/// `{name}` placeholders and identifier text between them.
#[cfg(feature = "tenancy")]
fn parse_template(logical: &str, template: &str) -> Result<Vec<Part>, SchemaAliasError> {
    let bad = |why: &str| {
        SchemaAliasError::new(format!(
            "[tenancy.schema_aliases.map] {logical} = \"{template}\": {why}"
        ))
    };
    let mut parts = Vec::new();
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('{') {
            let end = after.find('}').ok_or_else(|| bad("a `{` is not closed"))?;
            let name = &after[..end];
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(bad("a placeholder must be `{capture_name}`"));
            }
            parts.push(Part::Capture(name.to_owned()));
            rest = &after[end + 1..];
        } else {
            let end = rest.find('{').unwrap_or(rest.len());
            let text = &rest[..end];
            if !text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(bad(
                    "text outside `{…}` may hold only letters, digits and `_`",
                ));
            }
            parts.push(Part::Text(text.to_owned()));
            rest = &rest[end..];
        }
    }
    Ok(parts)
}

// ---------------------------------------------------------------- the installed rule

static CONFIGURED: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "tenancy")]
fn installed() -> &'static RwLock<Option<Arc<SchemaAliasRule>>> {
    static RULE: std::sync::OnceLock<RwLock<Option<Arc<SchemaAliasRule>>>> =
        std::sync::OnceLock::new();
    RULE.get_or_init(Default::default)
}

/// Install the process-wide rule, or remove it with `None`. Clears the
/// cached names. `Cli::with_settings` calls it from
/// `[tenancy.schema_aliases]`; call it yourself before the first query
/// when you build the rule in code.
///
/// # Errors
/// A model's logical name that the rule's map lacks (see
/// [`SchemaAliasRule::check_models`]). Nothing is installed then.
#[cfg(feature = "tenancy")]
pub fn install_schema_aliases(rule: Option<SchemaAliasRule>) -> Result<(), SchemaAliasError> {
    if let Some(r) = &rule {
        r.check_models()?;
    }
    let mut slot = installed()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    CONFIGURED.store(rule.is_some(), Ordering::Release);
    *slot = rule.map(Arc::new);
    cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    Ok(())
}

/// The installed rule, if any.
#[cfg(feature = "tenancy")]
#[must_use]
pub fn schema_alias_rule() -> Option<Arc<SchemaAliasRule>> {
    if !CONFIGURED.load(Ordering::Acquire) {
        return None;
    }
    installed()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// `true` once a rule is installed.
#[must_use]
pub fn schema_aliases_configured() -> bool {
    CONFIGURED.load(Ordering::Acquire)
}

/// The names `tenant` (a database or schema name) gets under the
/// installed rule. With no rule: logical.
#[must_use]
pub fn names_for(tenant: &str) -> SchemaNames {
    #[cfg(feature = "tenancy")]
    if let Some(rule) = schema_alias_rule() {
        return rule.resolve(tenant);
    }
    let _ = tenant;
    SchemaNames::logical()
}

/// The names with no tenant: the installed rule's `on_no_match`.
#[must_use]
pub fn no_tenant_names() -> SchemaNames {
    #[cfg(feature = "tenancy")]
    if let Some(rule) = schema_alias_rule() {
        return rule.no_tenant();
    }
    SchemaNames::logical()
}

// ---------------------------------------------------------------- per pool

/// Most database names kept resolved at once.
const CACHE_CAP: usize = 10_000;

type Cache = RwLock<std::collections::HashMap<String, SchemaNames>>;

fn cache() -> &'static Cache {
    static CACHE: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The database (Postgres schema mode: the schema) `pool` runs in, as the
/// rule sees it. `None` on SQLite.
#[must_use]
pub fn pool_target_name(pool: &Pool) -> Option<String> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => super::pool::pg_schema_tag(p)
            .or_else(|| p.connect_options().get_database().map(str::to_owned)),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => p.connect_options().get_database().map(str::to_owned),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => None,
    }
}

/// The names queries through `pool` use: from its own database name,
/// resolved once per name and cached.
#[must_use]
pub fn for_pool(pool: &Pool) -> SchemaNames {
    if !schema_aliases_configured() {
        return SchemaNames::logical();
    }
    let Some(name) = pool_target_name(pool) else {
        return SchemaNames::refused(match pool.dialect().kind() {
            super::DialectKind::Sqlite => {
                "schema aliases need MySQL (sibling databases) or Postgres (schemas); \
                 SQLite is not supported"
            }
            _ => "the pool names no database",
        });
    };
    names_cached(&name)
}

/// Refuse a registry whose database name the rule matches: the registry
/// must get the `on_no_match` names, never a tenant's.
///
/// # Errors
/// The registry's name matches the pattern.
pub fn check_registry(registry: &Pool) -> Result<(), SchemaAliasError> {
    #[cfg(feature = "tenancy")]
    if let (Some(rule), Some(name)) = (schema_alias_rule(), pool_target_name(registry)) {
        if rule.matches(&name) {
            return Err(SchemaAliasError::new(format!(
                "the registry database `{name}` matches [tenancy.schema_aliases] pattern; \
                 it would read a tenant's aliased schemas. Narrow the pattern"
            )));
        }
    }
    let _ = registry;
    Ok(())
}

/// [`names_for`], cached by name.
pub(crate) fn names_cached(name: &str) -> SchemaNames {
    if let Some(hit) = cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(name)
    {
        return hit.clone();
    }
    let names = names_for(name);
    let mut cache = cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Keyed by name, so a new URL is a new entry and none goes stale;
    // the cap only bounds a fleet of databases that come and go.
    if cache.len() >= CACHE_CAP {
        cache.clear();
    }
    cache.insert(name.to_owned(), names.clone());
    names
}

// ---------------------------------------------------------------- render context

thread_local! {
    /// The names for the statement being written on this thread, set
    /// only around a synchronous compile.
    static RENDER: std::cell::RefCell<Option<SchemaNames>> = const { std::cell::RefCell::new(None) };
}

tokio::task_local! {
    /// The task's tenant names: a tenant request, a `with_tenant` pass,
    /// a job or a tenant migration.
    pub(crate) static AMBIENT: SchemaNames;
}

tokio::task_local! {
    /// One request's slot, filled when its tenant's pool is resolved:
    /// the extractor runs inside the handler, below the scope.
    static REQUEST: Arc<std::sync::OnceLock<SchemaNames>>;
}

/// Run `fut` (one request) with an empty tenant slot. Nesting reuses
/// the outer slot.
pub async fn request_scope<F, T>(fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    if REQUEST.try_with(|_| ()).is_ok() {
        return fut.await;
    }
    REQUEST
        .scope(Arc::new(std::sync::OnceLock::new()), fut)
        .await
}

/// Fill the request's slot from its tenant's `pool`. Set once: one
/// request, one tenant. No-op outside [`request_scope`].
pub(crate) fn record_request(pool: &Pool) {
    if !schema_aliases_configured() {
        return;
    }
    let _ = REQUEST.try_with(|slot| {
        if slot.get().is_none() {
            let _ = slot.set(for_pool(pool));
        }
    });
}

/// Run `f` (a synchronous compile) with `names` for every aliased table
/// it writes. `None` leaves the current names.
pub(crate) fn render_in<R>(names: Option<SchemaNames>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<SchemaNames>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0.take();
            RENDER.with(|r| *r.borrow_mut() = prev);
        }
    }
    let Some(names) = names else {
        return f();
    };
    let prev = RENDER.with(|r| r.borrow_mut().replace(names));
    let _restore = Restore(prev);
    f()
}

/// Run `f`, a synchronous compile such as `MySql.compile_select(&q)`,
/// with `names` for every `schema = "…"` table it writes.
///
/// ```
/// use rustango::sql::{compile_with_names, SchemaNames};
///
/// let names = SchemaNames::mapped("t1_web", [("dw", "t1_dw")]).unwrap();
/// let n = compile_with_names(names, || 1 + 1);
/// assert_eq!(n, 2);
/// ```
pub fn compile_with_names<R>(names: SchemaNames, f: impl FnOnce() -> R) -> R {
    render_in(Some(names), f)
}

/// Compile with `pool`'s names.
pub(crate) fn render_on<R>(pool: &Pool, f: impl FnOnce() -> R) -> R {
    if !schema_aliases_configured() {
        return f();
    }
    render_in(Some(for_pool(pool)), f)
}

/// The names a statement written now uses: the compile's own, else the
/// task's tenant, else the no-tenant names.
#[must_use]
pub fn current_names() -> SchemaNames {
    if let Some(n) = RENDER.with(|r| r.borrow().clone()) {
        return n;
    }
    if !schema_aliases_configured() {
        return SchemaNames::logical();
    }
    if let Ok(n) = AMBIENT.try_with(Clone::clone) {
        return n;
    }
    if let Some(n) = REQUEST.try_with(|s| s.get().cloned()).ok().flatten() {
        return n;
    }
    no_tenant_names()
}

/// The task's tenant names, if a scope set them.
#[must_use]
pub fn ambient_names() -> Option<SchemaNames> {
    AMBIENT
        .try_with(Clone::clone)
        .ok()
        .or_else(|| REQUEST.try_with(|s| s.get().cloned()).ok().flatten())
}

/// Run `fut` with `names` as the task's tenant names, for queries on
/// connections that do not name their database.
pub async fn with_schema_names<F, T>(names: SchemaNames, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    AMBIENT.scope(names, fut).await
}

/// [`with_schema_names`] with `pool`'s names.
pub async fn with_pool_schema_names<F, T>(pool: &Pool, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    if !schema_aliases_configured() {
        return fut.await;
    }
    with_schema_names(for_pool(pool), fut).await
}

// ---------------------------------------------------------------- raw SQL

/// Something that knows which database its queries run on.
pub trait SchemaSource {
    /// The names its queries use.
    fn schema_names(&self) -> SchemaNames;
}

impl SchemaSource for SchemaNames {
    fn schema_names(&self) -> SchemaNames {
        self.clone()
    }
}

impl SchemaSource for Pool {
    fn schema_names(&self) -> SchemaNames {
        for_pool(self)
    }
}

impl SchemaSource for super::PoolTx<'_> {
    fn schema_names(&self) -> SchemaNames {
        self.schema_names()
    }
}

impl SchemaSource for super::PoolConn {
    fn schema_names(&self) -> SchemaNames {
        self.schema_names()
    }
}

macro_rules! sqlx_pool_source {
    ($feature:literal, $db:ty) => {
        #[cfg(feature = $feature)]
        impl SchemaSource for sqlx::Pool<$db> {
            fn schema_names(&self) -> SchemaNames {
                for_pool(&Pool::from(self.clone()))
            }
        }
    };
}
sqlx_pool_source!("postgres", sqlx::Postgres);
sqlx_pool_source!("mysql", sqlx::MySql);
sqlx_pool_source!("sqlite", sqlx::Sqlite);

/// The task's tenant: what a bare connection in a tenant request, job or
/// `with_tenant` pass uses.
#[derive(Debug, Clone, Copy, Default)]
pub struct CurrentTask;

impl SchemaSource for CurrentTask {
    fn schema_names(&self) -> SchemaNames {
        current_names()
    }
}

/// The physical name of `logical` for raw SQL on `source`: a pool, a
/// transaction or connection taken from one, a tenant extractor, or
/// [`CurrentTask`].
///
/// ```ignore
/// let dw = rustango::sql::tenant_schema(t.pool(), "data_warehouse")?;
/// let sql = format!("SELECT COUNT(*) FROM `{dw}`.`facts`");
/// ```
///
/// # Errors
/// As [`SchemaNames::physical`].
pub fn tenant_schema<S: SchemaSource + ?Sized>(
    source: &S,
    logical: &str,
) -> Result<String, SchemaAliasError> {
    source.schema_names().physical(logical).map(str::to_owned)
}

/// [`tenant_schema`] for a bare driver connection: asks the server which
/// database (Postgres: `current_schema()`) it is on.
///
/// # Errors
/// The query failing, or as [`SchemaNames::physical`].
pub async fn tenant_schema_on<'c, E>(conn: E, logical: &str) -> Result<String, super::ExecError>
where
    E: super::SqlExecutor<'c>,
{
    if !schema_aliases_configured() {
        return Ok(logical.to_owned());
    }
    let sql = match conn.dialect().kind() {
        super::DialectKind::Postgres => "SELECT current_schema()::text",
        super::DialectKind::Mysql => "SELECT DATABASE()",
        super::DialectKind::Sqlite => {
            return Err(SchemaAliasError::new(
                "schema aliases need MySQL or Postgres; SQLite is not supported",
            )
            .into())
        }
    };
    let rows = super::executor::run_on(
        conn,
        sql,
        super::BindParams::default(),
        super::executor::first_opt_string,
    )
    .await?;
    let name = rows.into_iter().next().flatten().ok_or_else(|| {
        super::ExecError::from(SchemaAliasError::new("the connection is on no database"))
    })?;
    Ok(names_cached(&name).physical(logical)?.to_owned())
}

#[cfg(test)]
#[cfg(feature = "tenancy")]
mod tests {
    use super::*;

    fn rule(on: OnNoMatch) -> SchemaAliasRule {
        SchemaAliasRule::new(
            r"^(?P<prefix>deep_[0-9a-f]{12})_web$",
            on,
            [
                ("data_warehouse", "{prefix}_dw"),
                ("entity_config", "{prefix}_ec"),
            ],
        )
        .unwrap()
    }

    #[test]
    fn a_match_renders_each_template() {
        let n = rule(OnNoMatch::Error).resolve("deep_0123456789ab_web");
        assert_eq!(
            n.physical("data_warehouse").unwrap(),
            "deep_0123456789ab_dw"
        );
        assert_eq!(n.physical("entity_config").unwrap(), "deep_0123456789ab_ec");
        assert_eq!(n.tenant(), Some("deep_0123456789ab_web"));
        assert_eq!(
            n.siblings(),
            vec!["deep_0123456789ab_dw", "deep_0123456789ab_ec"]
        );
    }

    #[test]
    fn two_tenants_get_two_names() {
        let r = rule(OnNoMatch::Error);
        let a = r.resolve("deep_aaaaaaaaaaaa_web");
        let b = r.resolve("deep_bbbbbbbbbbbb_web");
        assert_ne!(
            a.physical("data_warehouse").unwrap(),
            b.physical("data_warehouse").unwrap()
        );
    }

    #[test]
    fn no_match_follows_on_no_match() {
        let e = rule(OnNoMatch::Error).resolve("registry");
        assert!(e
            .physical("data_warehouse")
            .unwrap_err()
            .to_string()
            .contains("does not match"));
        let l = rule(OnNoMatch::Logical).resolve("registry");
        assert_eq!(l.physical("data_warehouse").unwrap(), "data_warehouse");
        assert!(rule(OnNoMatch::Error).no_tenant().refusal().is_some());
        assert!(rule(OnNoMatch::Logical).no_tenant().refusal().is_none());
    }

    #[test]
    fn a_name_missing_from_the_map_is_an_error_even_on_a_match() {
        let n = rule(OnNoMatch::Logical).resolve("deep_0123456789ab_web");
        let err = n.physical("datamarts").unwrap_err().to_string();
        assert!(err.contains("no entry"), "{err}");
    }

    #[test]
    fn rule_validation_errors() {
        let bad_regex = SchemaAliasRule::new("(", OnNoMatch::Error, [("a", "b")]);
        assert!(bad_regex
            .unwrap_err()
            .to_string()
            .contains("does not compile"));
        let unknown = SchemaAliasRule::new(r"^(?P<p>x)$", OnNoMatch::Error, [("a", "{q}_dw")]);
        assert!(unknown
            .unwrap_err()
            .to_string()
            .contains("not a named capture"));
        let unnamed = SchemaAliasRule::new(r"^(x)$", OnNoMatch::Error, [("a", "{1}")]);
        assert!(unnamed
            .unwrap_err()
            .to_string()
            .contains("not a named capture"));
        let text = SchemaAliasRule::new(r"^(?P<p>x)$", OnNoMatch::Error, [("a", "{p}-dw")]);
        assert!(text.unwrap_err().to_string().contains("letters, digits"));
        let open = SchemaAliasRule::new(r"^(?P<p>x)$", OnNoMatch::Error, [("a", "{p")]);
        assert!(open.unwrap_err().to_string().contains("not closed"));
        let key = SchemaAliasRule::new(r"^(?P<p>x)$", OnNoMatch::Error, [("a-b", "{p}")]);
        assert!(key
            .unwrap_err()
            .to_string()
            .contains("not a valid identifier"));
        assert!(OnNoMatch::parse("ignore").is_err());
    }

    #[test]
    fn a_rendered_name_that_is_no_identifier_is_refused() {
        let r = SchemaAliasRule::new(r"^(?P<p>.*)$", OnNoMatch::Error, [("a", "{p}_x")]).unwrap();
        let n = r.resolve("9bad");
        assert!(n
            .physical("a")
            .unwrap_err()
            .to_string()
            .contains("not a valid identifier"));
    }

    #[test]
    fn a_fixed_template_maps_to_itself() {
        let r = SchemaAliasRule::new(r"^(?P<p>.*)_web$", OnNoMatch::Error, [("shared", "shared")])
            .unwrap();
        assert_eq!(r.resolve("x_web").physical("shared").unwrap(), "shared");
    }
}
