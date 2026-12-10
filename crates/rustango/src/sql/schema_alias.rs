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
//!   no-tenant rule (`no_tenant`).
//!
//! [`tenant_schema`] gives raw SQL the same answer, and
//! [`tenant_schema_on`] asks the server which database a bare
//! connection is on.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use super::Pool;

/// Why a physical name could not be given, or a rule was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SchemaAliasError {
    /// The pattern is not a valid regex.
    #[error("[tenancy.schema_aliases] pattern does not compile: {reason}")]
    #[non_exhaustive]
    BadPattern { reason: String },
    /// A template names a capture the pattern lacks.
    #[error(
        "[tenancy.schema_aliases.map] {logical}: `{{{capture}}}` is not a named capture of \
         the pattern (it has: {})",
        list_or_none(captures)
    )]
    #[non_exhaustive]
    UnknownCapture {
        logical: String,
        capture: String,
        captures: Vec<String>,
    },
    /// A per-tenant template leaves out one of the pattern's captures.
    #[error("[tenancy.schema_aliases.map] {logical} does not use the capture `{{{capture}}}`")]
    #[non_exhaustive]
    UnusedCapture { logical: String, capture: String },
    /// A template that does not parse.
    #[error("[tenancy.schema_aliases.map] {logical} = \"{template}\": {reason}")]
    #[non_exhaustive]
    BadTemplate {
        logical: String,
        template: String,
        reason: &'static str,
    },
    /// A name that is not an identifier.
    #[error(
        "{what} `{name}` is not a valid identifier ([A-Za-z_][A-Za-z0-9_]*, at most 63 bytes)"
    )]
    #[non_exhaustive]
    InvalidName { what: &'static str, name: String },
    /// A name the database or the framework keeps for itself.
    #[error("`{name}` is a reserved name")]
    #[non_exhaustive]
    Reserved { name: String },
    /// The rule's map has no entry for a model's logical name.
    #[error(
        "schema `{logical}` has no entry in [tenancy.schema_aliases.map] (tenant database \
         `{tenant}`)"
    )]
    #[non_exhaustive]
    NoMapEntry { logical: String, tenant: String },
    /// The tenant's database name does not match the pattern.
    #[error(
        "cannot name schema `{logical}`: database `{tenant}` does not match \
         [tenancy.schema_aliases] pattern `{pattern}`"
    )]
    #[non_exhaustive]
    NoMatch {
        logical: String,
        tenant: String,
        pattern: String,
    },
    /// No tenant is known here and `no_tenant = "error"`.
    #[error(
        "cannot name schema `{logical}`: no tenant database is known here, and \
         [tenancy.schema_aliases] no_tenant = \"error\""
    )]
    #[non_exhaustive]
    NoTenant { logical: String },
    /// The backend or connection cannot have per-tenant names.
    #[error("cannot name schema `{logical}`: {reason}")]
    #[non_exhaustive]
    Unsupported {
        logical: String,
        reason: &'static str,
    },
    /// Models whose logical name the rule's map lacks.
    #[error("[tenancy.schema_aliases.map] has no entry for: {}", models.join(", "))]
    #[non_exhaustive]
    MissingModels { models: Vec<String> },
    /// A name another owner already has.
    #[error("`{name}` collides with {with}")]
    #[non_exhaustive]
    Collision { name: String, with: String },
    /// The rule renders another name than the one claimed for `logical`.
    #[error(
        "schema `{logical}` was claimed as `{claimed}`, but [tenancy.schema_aliases] now gives \
         `{now}`; restore the rule"
    )]
    #[non_exhaustive]
    RuleChanged {
        logical: String,
        claimed: String,
        now: String,
    },
    /// A rule is installed already.
    #[error("[tenancy.schema_aliases] is installed already")]
    AlreadyInstalled,
}

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}

/// What aliased queries get with no tenant: the registry, the apex, a CLI
/// verb (`[tenancy.schema_aliases] no_tenant`).
#[cfg(any(feature = "config", feature = "tenancy"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum NoTenant {
    /// Refuse every query on an aliased model. The default.
    #[default]
    Error,
    /// Use the logical names as they are.
    Logical,
}

/// The physical names for one database, resolved once.
///
/// Cheap to clone. [`SchemaNames::physical`] maps a logical name.
#[derive(Debug, Clone)]
pub struct SchemaNames(Inner);

#[derive(Debug, Clone)]
enum Inner {
    /// No rule, or no match with `no_tenant = "logical"`.
    Logical,
    /// The rule matched `tenant`.
    Mapped(Arc<Mapped>),
    /// Every aliased name is refused, for this reason.
    Refused(Arc<Refusal>),
}

#[derive(Debug)]
struct Mapped {
    tenant: String,
    names: BTreeMap<String, String>,
}

/// Why every aliased name of a [`SchemaNames`] is refused.
#[derive(Debug)]
pub(crate) enum Refusal {
    #[cfg(feature = "tenancy")]
    NoMatch {
        tenant: String,
        pattern: String,
    },
    #[cfg(feature = "tenancy")]
    NoTenant,
    Unsupported(&'static str),
    /// The rule rendered a bad name for this tenant.
    #[cfg(feature = "tenancy")]
    Rendered(SchemaAliasError),
}

impl Refusal {
    fn error(&self, logical: &str) -> SchemaAliasError {
        let logical = logical.to_owned();
        match self {
            #[cfg(feature = "tenancy")]
            Self::NoMatch { tenant, pattern } => SchemaAliasError::NoMatch {
                logical,
                tenant: tenant.clone(),
                pattern: pattern.clone(),
            },
            #[cfg(feature = "tenancy")]
            Self::NoTenant => SchemaAliasError::NoTenant { logical },
            Self::Unsupported(reason) => SchemaAliasError::Unsupported { logical, reason },
            #[cfg(feature = "tenancy")]
            Self::Rendered(e) => e.clone(),
        }
    }
}

impl SchemaNames {
    /// Logical names used as they are: the behaviour with no rule.
    pub(crate) fn logical() -> Self {
        Self(Inner::Logical)
    }

    pub(crate) fn refused(why: Refusal) -> Self {
        Self(Inner::Refused(Arc::new(why)))
    }

    /// Names given by hand: `tenant`'s logical to physical map. For tests
    /// and for code that resolves names itself.
    ///
    /// # Errors
    /// [`SchemaAliasError::InvalidName`] for a physical name that is not an
    /// identifier.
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
    /// The names were refused ([`SchemaAliasError::NoTenant`],
    /// [`SchemaAliasError::NoMatch`], [`SchemaAliasError::Unsupported`]), or
    /// the rule's map has no `logical` ([`SchemaAliasError::NoMapEntry`]).
    pub fn physical<'a>(&'a self, logical: &'a str) -> Result<&'a str, SchemaAliasError> {
        match &self.0 {
            Inner::Logical => Ok(logical),
            Inner::Mapped(m) => m.names.get(logical).map(String::as_str).ok_or_else(|| {
                SchemaAliasError::NoMapEntry {
                    logical: logical.to_owned(),
                    tenant: m.tenant.clone(),
                }
            }),
            Inner::Refused(why) => Err(why.error(logical)),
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

    /// `true` when every aliased name is refused.
    #[cfg(all(test, feature = "tenancy"))]
    fn is_refused(&self) -> bool {
        matches!(self.0, Inner::Refused(_))
    }

    /// The physical names other than the tenant's own database, sorted
    /// and without repeats: the sibling databases (or schemas).
    #[cfg(feature = "tenancy")]
    pub(crate) fn siblings(&self) -> Vec<&str> {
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
pub(crate) fn check_identifier(name: &str, what: &'static str) -> Result<(), SchemaAliasError> {
    let mut bytes = name.bytes();
    let ok = name.len() <= 63
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(SchemaAliasError::InvalidName {
            what,
            name: name.to_owned(),
        })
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
/// use rustango::tenancy::{NoTenant, SchemaAliasRule};
///
/// let rule = SchemaAliasRule::new(
///     r"^(?P<prefix>deep_[0-9a-f]{12})_web$",
///     NoTenant::Error,
///     [("data_warehouse", "{prefix}_dw")],
/// )
/// .unwrap();
/// rustango::tenancy::install_schema_aliases(Some(rule)).unwrap();
/// ```
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone)]
pub struct SchemaAliasRule {
    pattern: regex::Regex,
    no_tenant: NoTenant,
    map: BTreeMap<String, Vec<Part>>,
}

#[cfg(feature = "tenancy")]
impl SchemaAliasRule {
    /// Build and check a rule: the regex compiles, every `{name}` in a
    /// template is a named capture of it, and the logical names and the
    /// template text are identifier characters.
    ///
    /// # Errors
    /// The first problem found: [`SchemaAliasError::BadPattern`],
    /// [`SchemaAliasError::UnknownCapture`], [`SchemaAliasError::BadTemplate`]
    /// or [`SchemaAliasError::InvalidName`].
    pub fn new<I, K, V>(
        pattern: &str,
        no_tenant: NoTenant,
        map: I,
    ) -> Result<Self, SchemaAliasError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let regex = regex::Regex::new(pattern).map_err(|e| SchemaAliasError::BadPattern {
            reason: e.to_string(),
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
                        return Err(SchemaAliasError::UnknownCapture {
                            logical,
                            capture: c.clone(),
                            captures: captures.iter().map(|c| (*c).to_owned()).collect(),
                        });
                    }
                    _ => {}
                }
            }
            if parts.is_empty() {
                return Err(SchemaAliasError::BadTemplate {
                    logical,
                    template,
                    reason: "it is empty",
                });
            }
            out.insert(logical, parts);
        }
        Ok(Self {
            pattern: regex,
            no_tenant,
            map: out,
        })
    }

    /// The names for a tenant whose database (Postgres schema mode: its
    /// schema) is `tenant`.
    pub(crate) fn resolve(&self, tenant: &str) -> SchemaNames {
        let Some(caps) = self.pattern.captures(tenant) else {
            return match self.no_tenant {
                NoTenant::Logical => SchemaNames::logical(),
                NoTenant::Error => SchemaNames::refused(Refusal::NoMatch {
                    tenant: tenant.to_owned(),
                    pattern: self.pattern.as_str().to_owned(),
                }),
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
                return SchemaNames::refused(Refusal::Rendered(e));
            }
            names.insert(logical.clone(), physical);
        }
        SchemaNames(Inner::Mapped(Arc::new(Mapped {
            tenant: tenant.to_owned(),
            names,
        })))
    }

    /// The names with no tenant (the registry, the apex, a CLI verb):
    /// `no_tenant` decides.
    pub(crate) fn no_tenant(&self) -> SchemaNames {
        match self.no_tenant {
            NoTenant::Logical => SchemaNames::logical(),
            NoTenant::Error => SchemaNames::refused(Refusal::NoTenant),
        }
    }

    /// `true` when `name` matches the pattern.
    pub(crate) fn matches(&self, name: &str) -> bool {
        self.pattern.is_match(name)
    }

    /// Every model's `schema` must be in the map: a missing one is an
    /// error at boot rather than on the first query.
    ///
    /// # Errors
    /// [`SchemaAliasError::MissingModels`] naming the models whose logical
    /// name the map lacks.
    pub(crate) fn check_models(&self) -> Result<(), SchemaAliasError> {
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
        Err(SchemaAliasError::MissingModels { models: missing })
    }
}

/// `{name}` placeholders and identifier text between them.
#[cfg(feature = "tenancy")]
fn parse_template(logical: &str, template: &str) -> Result<Vec<Part>, SchemaAliasError> {
    let bad = |reason: &'static str| SchemaAliasError::BadTemplate {
        logical: logical.to_owned(),
        template: template.to_owned(),
        reason,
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

const SQLITE_UNSUPPORTED: &str =
    "schema aliases need MySQL (sibling databases) or Postgres (schemas); SQLite is not supported";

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
/// [`SchemaAliasError::MissingModels`]: a model's logical name that the
/// rule's map lacks. Nothing is installed then.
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
pub(crate) fn schema_alias_rule() -> Option<Arc<SchemaAliasRule>> {
    if !CONFIGURED.load(Ordering::Acquire) {
        return None;
    }
    installed()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// `true` once a rule is installed.
pub(crate) fn schema_aliases_configured() -> bool {
    CONFIGURED.load(Ordering::Acquire)
}

/// The names `tenant` (a database or schema name) gets under the
/// installed rule. With no rule: logical.
pub(crate) fn names_for(tenant: &str) -> SchemaNames {
    #[cfg(feature = "tenancy")]
    if let Some(rule) = schema_alias_rule() {
        return rule.resolve(tenant);
    }
    let _ = tenant;
    SchemaNames::logical()
}

/// The names with no tenant: the installed rule's `no_tenant`.
pub(crate) fn no_tenant_names() -> SchemaNames {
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
pub(crate) fn pool_target_name(pool: &Pool) -> Option<String> {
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
pub(crate) fn for_pool(pool: &Pool) -> SchemaNames {
    if !schema_aliases_configured() {
        return SchemaNames::logical();
    }
    let Some(name) = pool_target_name(pool) else {
        return SchemaNames::refused(Refusal::Unsupported(match pool.dialect().kind() {
            super::DialectKind::Sqlite => SQLITE_UNSUPPORTED,
            _ => "the pool names no database",
        }));
    };
    names_cached(&name)
}

/// Refuse a registry whose database name the rule matches: the registry
/// must get the `no_tenant` names, never a tenant's.
///
/// # Errors
/// [`SchemaAliasError::Collision`]: the registry's name matches the pattern.
#[cfg(feature = "tenancy")]
pub(crate) fn check_registry(registry: &Pool) -> Result<(), SchemaAliasError> {
    if let (Some(rule), Some(name)) = (schema_alias_rule(), pool_target_name(registry)) {
        if rule.matches(&name) {
            return Err(SchemaAliasError::Collision {
                name,
                with: "the [tenancy.schema_aliases] pattern: the registry would read a \
                       tenant's aliased schemas. Narrow the pattern"
                    .to_owned(),
            });
        }
    }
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
#[cfg(feature = "tenancy")]
pub(crate) async fn request_scope<F, T>(fut: F) -> T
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
#[cfg(feature = "tenancy")]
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
pub(crate) fn current_names() -> SchemaNames {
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
pub(crate) fn ambient_names() -> Option<SchemaNames> {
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
#[cfg(feature = "tenancy")]
pub(crate) async fn with_pool_schema_names<F, T>(pool: &Pool, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    if !schema_aliases_configured() {
        return fut.await;
    }
    with_schema_names(for_pool(pool), fut).await
}

// ---------------------------------------------------------------- raw SQL

pub(crate) mod sealed {
    /// Only the framework's connection targets name their database.
    pub trait Sealed {}
}

/// Something that knows which database its queries run on: a [`Pool`], a
/// [`PoolTx`](super::PoolTx) or [`PoolConn`](super::PoolConn) taken from
/// one, a tenant extractor, [`SchemaNames`] or [`CurrentTask`]. Sealed.
pub trait SchemaSource: sealed::Sealed {
    /// The names its queries use.
    fn schema_names(&self) -> SchemaNames;
}

impl sealed::Sealed for SchemaNames {}
impl SchemaSource for SchemaNames {
    fn schema_names(&self) -> SchemaNames {
        self.clone()
    }
}

impl sealed::Sealed for Pool {}
impl SchemaSource for Pool {
    fn schema_names(&self) -> SchemaNames {
        for_pool(self)
    }
}

impl sealed::Sealed for super::PoolTx<'_> {}
impl SchemaSource for super::PoolTx<'_> {
    fn schema_names(&self) -> SchemaNames {
        self.schema_names()
    }
}

impl sealed::Sealed for super::PoolConn {}
impl SchemaSource for super::PoolConn {
    fn schema_names(&self) -> SchemaNames {
        self.schema_names()
    }
}

macro_rules! sqlx_pool_source {
    ($feature:literal, $db:ty) => {
        #[cfg(feature = $feature)]
        impl sealed::Sealed for sqlx::Pool<$db> {}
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

impl sealed::Sealed for CurrentTask {}
impl SchemaSource for CurrentTask {
    fn schema_names(&self) -> SchemaNames {
        current_names()
    }
}

/// The physical name of `logical` for raw SQL on `source`.
///
/// ```
/// use rustango::sql::{tenant_schema, CurrentTask};
/// // In a tenant handler pass its pool; with no rule a name is its own.
/// let dw = tenant_schema("data_warehouse", &CurrentTask)?;
/// assert_eq!(dw, "data_warehouse");
/// let sql = format!("SELECT COUNT(*) FROM `{dw}`.`facts`");
/// # Ok::<(), rustango::sql::SchemaAliasError>(())
/// ```
///
/// # Errors
/// As [`SchemaNames::physical`].
pub fn tenant_schema<S: SchemaSource + ?Sized>(
    logical: &str,
    source: &S,
) -> Result<String, SchemaAliasError> {
    source.schema_names().physical(logical).map(str::to_owned)
}

/// [`tenant_schema`] for a bare driver connection: asks the server which
/// database (Postgres: `current_schema()`) it is on.
///
/// # Errors
/// The query failing, [`SchemaAliasError::Unsupported`] on SQLite or a
/// connection on no database, or as [`SchemaNames::physical`].
pub async fn tenant_schema_on<'c, E>(logical: &str, conn: E) -> Result<String, super::ExecError>
where
    E: super::SqlExecutor<'c>,
{
    if !schema_aliases_configured() {
        return Ok(logical.to_owned());
    }
    let unsupported = |reason| SchemaAliasError::Unsupported {
        logical: logical.to_owned(),
        reason,
    };
    let sql = match conn.dialect().kind() {
        super::DialectKind::Postgres => "SELECT current_schema()::text",
        super::DialectKind::Mysql => "SELECT DATABASE()",
        super::DialectKind::Sqlite => return Err(unsupported(SQLITE_UNSUPPORTED).into()),
    };
    let rows = super::executor::run_on(
        conn,
        sql,
        super::BindParams::default(),
        super::executor::first_opt_string,
    )
    .await?;
    let name = rows
        .into_iter()
        .next()
        .flatten()
        .ok_or_else(|| unsupported("the connection is on no database"))?;
    Ok(names_cached(&name).physical(logical)?.to_owned())
}

#[cfg(test)]
#[cfg(feature = "tenancy")]
mod tests {
    use super::*;

    fn rule(on: NoTenant) -> SchemaAliasRule {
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
        let n = rule(NoTenant::Error).resolve("deep_0123456789ab_web");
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
        let r = rule(NoTenant::Error);
        let a = r.resolve("deep_aaaaaaaaaaaa_web");
        let b = r.resolve("deep_bbbbbbbbbbbb_web");
        assert_ne!(
            a.physical("data_warehouse").unwrap(),
            b.physical("data_warehouse").unwrap()
        );
    }

    #[test]
    fn no_match_follows_no_tenant() {
        let e = rule(NoTenant::Error).resolve("registry");
        assert!(e
            .physical("data_warehouse")
            .unwrap_err()
            .to_string()
            .contains("does not match"));
        let l = rule(NoTenant::Logical).resolve("registry");
        assert_eq!(l.physical("data_warehouse").unwrap(), "data_warehouse");
        assert!(rule(NoTenant::Error).no_tenant().is_refused());
        assert!(!rule(NoTenant::Logical).no_tenant().is_refused());
        assert!(matches!(
            rule(NoTenant::Error).no_tenant().physical("data_warehouse"),
            Err(SchemaAliasError::NoTenant { .. })
        ));
    }

    #[test]
    fn a_name_missing_from_the_map_is_an_error_even_on_a_match() {
        let n = rule(NoTenant::Logical).resolve("deep_0123456789ab_web");
        let err = n.physical("datamarts").unwrap_err().to_string();
        assert!(err.contains("no entry"), "{err}");
    }

    #[test]
    fn rule_validation_errors() {
        let bad_regex = SchemaAliasRule::new("(", NoTenant::Error, [("a", "b")]);
        assert!(bad_regex
            .unwrap_err()
            .to_string()
            .contains("does not compile"));
        let unknown = SchemaAliasRule::new(r"^(?P<p>x)$", NoTenant::Error, [("a", "{q}_dw")]);
        assert!(unknown
            .unwrap_err()
            .to_string()
            .contains("not a named capture"));
        let unnamed = SchemaAliasRule::new(r"^(x)$", NoTenant::Error, [("a", "{1}")]);
        assert!(unnamed
            .unwrap_err()
            .to_string()
            .contains("not a named capture"));
        let text = SchemaAliasRule::new(r"^(?P<p>x)$", NoTenant::Error, [("a", "{p}-dw")]);
        assert!(text.unwrap_err().to_string().contains("letters, digits"));
        let open = SchemaAliasRule::new(r"^(?P<p>x)$", NoTenant::Error, [("a", "{p")]);
        assert!(open.unwrap_err().to_string().contains("not closed"));
        let key = SchemaAliasRule::new(r"^(?P<p>x)$", NoTenant::Error, [("a-b", "{p}")]);
        assert!(key
            .unwrap_err()
            .to_string()
            .contains("not a valid identifier"));
        assert!(serde_json::from_value::<NoTenant>(serde_json::json!("ignore")).is_err());
        assert_eq!(
            serde_json::from_value::<NoTenant>(serde_json::json!("logical")).unwrap(),
            NoTenant::Logical
        );
    }

    #[test]
    fn a_rendered_name_that_is_no_identifier_is_refused() {
        let r = SchemaAliasRule::new(r"^(?P<p>.*)$", NoTenant::Error, [("a", "{p}_x")]).unwrap();
        let n = r.resolve("9bad");
        assert!(n
            .physical("a")
            .unwrap_err()
            .to_string()
            .contains("not a valid identifier"));
    }

    #[test]
    fn a_fixed_template_maps_to_itself() {
        let r = SchemaAliasRule::new(r"^(?P<p>.*)_web$", NoTenant::Error, [("shared", "shared")])
            .unwrap();
        assert_eq!(r.resolve("x_web").physical("shared").unwrap(), "shared");
    }

    fn warehouse(no_tenant: NoTenant) -> SchemaAliasRule {
        SchemaAliasRule::new(
            r"^(?P<prefix>deep_[0-9a-f]{12})_web$",
            no_tenant,
            [("warehouse", "{prefix}_dw")],
        )
        .unwrap()
    }

    #[test]
    fn two_tenants_render_their_own_names() {
        let r = warehouse(NoTenant::Error);
        let a = r.resolve("deep_aaaaaaaaaaaa_web");
        let b = r.resolve("deep_bbbbbbbbbbbb_web");
        assert_eq!(a.physical("warehouse").unwrap(), "deep_aaaaaaaaaaaa_dw");
        assert_eq!(b.physical("warehouse").unwrap(), "deep_bbbbbbbbbbbb_dw");
    }

    #[test]
    fn an_unmatched_name_is_refused_or_logical() {
        let refused = warehouse(NoTenant::Error).resolve("registry");
        assert!(matches!(
            refused.physical("warehouse"),
            Err(SchemaAliasError::NoMatch { tenant, .. }) if tenant == "registry"
        ));
        let logical = warehouse(NoTenant::Logical).resolve("registry");
        assert_eq!(logical.physical("warehouse").unwrap(), "warehouse");
    }

    #[test]
    fn the_raw_helper_passes_logical_names_through() {
        assert_eq!(
            tenant_schema("warehouse", &SchemaNames::logical()).unwrap(),
            "warehouse"
        );
    }
}
