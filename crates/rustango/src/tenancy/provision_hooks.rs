//! What an app adds to a tenant's provisioning.
//!
//! - [`slug_from_name`]: a slug made from the tenant's name, so an operator
//!   types only the name.
//! - [`DatabaseNameTemplate`]: the name a saved server gives a new
//!   tenant's database, such as `app_{random:12}_web`.
//! - Hooks on [`TenantPools`](crate::tenancy::TenantPools):
//!   [`on_tenant_provisioned`](crate::tenancy::TenantPools::on_tenant_provisioned)
//!   runs the app's own setup inside the run, with [`ProvisionContext`];
//!   [`on_tenant_purged`](crate::tenancy::TenantPools::on_tenant_purged) undoes it;
//!   [`on_first_admin`](crate::tenancy::TenantPools::on_first_admin) makes the first
//!   admin in the app's own user table;
//!   [`tenant_status`](crate::tenancy::TenantPools::tenant_status) fills a small
//!   panel on the tenant's console page.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::core::tenant::Org;
use crate::core::Column as _;
use crate::sql::{DatabaseName, Pool};

use super::error::TenancyError;
use super::first_admin::{FirstAdmin, SetPasswordLink};
use super::provision::StepStatus;

/// What a hook returns when it fails. Any error type converts with `?`.
pub type HookError = Box<dyn std::error::Error + Send + Sync>;

type HookFuture<T> = Pin<Box<dyn Future<Output = Result<T, HookError>> + Send>>;

/// The longest slug [`slug_from_name`] makes, leaving room for a `-<n>`
/// suffix inside the 63 characters a hostname label allows.
const SLUG_BASE_MAX: usize = 56;

// ---------------------------------------------------------------- slugs

/// A slug for a tenant called `name`: [`slugify`](crate::text::slugify)
/// after Cyrillic and Greek are spelled in ASCII (`Café Zürich` →
/// `cafe-zurich`), at most 56 characters. `tenant` when no ASCII is left.
///
/// The result always passes the slug rule. It may be taken: provisioning
/// adds `-2`, `-3`, … when it is.
///
/// ```
/// use rustango::tenancy::provision_hooks::slug_from_name;
/// assert_eq!(slug_from_name("Café Zürich GmbH"), "cafe-zurich-gmbh");
/// assert_eq!(slug_from_name("  ACME, Inc.  "), "acme-inc");
/// assert_eq!(slug_from_name("Ørsted & Søn"), "orsted-son");
/// assert_eq!(slug_from_name("¿¡!?"), "tenant");
/// ```
#[must_use]
pub fn slug_from_name(name: &str) -> String {
    let mut slug = crate::text::slugify(&crate::text::transliterate(name));
    // `slugify` keeps non-ASCII letters when nothing else is left.
    if !slug.is_ascii() {
        slug.clear();
    }
    if slug.len() > SLUG_BASE_MAX {
        slug.truncate(SLUG_BASE_MAX);
        let kept = slug.trim_end_matches('-').len();
        slug.truncate(kept);
    }
    if slug.is_empty() {
        "tenant".to_owned()
    } else {
        slug
    }
}

/// Where a new tenant's host comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostFrom {
    /// `<slug>.<apex>`, so a slug whose host is taken is no use.
    Slug,
    /// The request names a host or a path prefix.
    Request,
}

impl HostFrom {
    pub(crate) fn of(host: &Option<String>, prefix: &Option<String>) -> Self {
        let given = |v: &Option<String>| v.as_deref().is_some_and(|v| !v.trim().is_empty());
        if given(host) || given(prefix) {
            Self::Request
        } else {
            Self::Slug
        }
    }

    /// Whether another tenant answers on the host `slug` would give.
    async fn taken(self, registry: &Pool, slug: &str) -> Result<bool, TenancyError> {
        let apex = super::server::configured_apex_domain();
        let (Self::Slug, Some(apex)) = (self, apex) else {
            return Ok(false);
        };
        let host = super::provision::host_on_apex(slug, &apex);
        Ok(super::org_host::host_claimed(registry, &host, None).await?)
    }
}

/// How many names one create tries before it gives up.
pub(crate) const SLUG_TRIES: usize = 5;

/// A slug made from a tenant's name. Nothing reserves it, so another create
/// may take it first: [`Self::again`] then makes the next one.
#[derive(Debug, Clone)]
pub(crate) struct PickedSlug {
    name: String,
    host: HostFrom,
    /// Set once the request's host was made from the slug.
    apex: Option<String>,
    /// Every slug picked so far; the last is the current one.
    tried: Vec<String>,
}

impl PickedSlug {
    pub(crate) async fn first(
        registry: &Pool,
        name: &str,
        host: HostFrom,
    ) -> Result<Self, TenancyError> {
        Ok(Self {
            name: name.to_owned(),
            host,
            apex: None,
            tried: vec![free_slug(registry, name, host, &[]).await?],
        })
    }

    pub(crate) fn slug(&self) -> &str {
        self.tried.last().map_or("", String::as_str)
    }

    /// The request's host is `<slug>.<apex>`.
    pub(crate) fn host_on(&mut self, apex: String) {
        self.apex = Some(apex);
    }

    pub(crate) fn tries_left(&self) -> bool {
        self.tried.len() < SLUG_TRIES
    }

    /// `request` under the next free slug, its default host included.
    pub(crate) async fn again(
        mut self,
        registry: &Pool,
        request: &super::provision::ProvisionRequest,
    ) -> Result<super::provision::ProvisionRequest, TenancyError> {
        let slug = free_slug(registry, &self.name, self.host, &self.tried).await?;
        let mut out = request.clone();
        if let Some(apex) = &self.apex {
            out.host_pattern = Some(super::provision::host_on_apex(&slug, apex));
        }
        self.tried.push(slug.clone());
        out.slug = slug;
        out.picked = Some(self);
        Ok(out)
    }
}

/// A free slug for a tenant called `name`, or `base-2`, `base-3`, … up to
/// `base-99`, then `base-` plus four random hex digits. A slug is taken
/// when a tenant has it, a run is creating a database for it, an open run
/// is provisioning it, the schema rule refuses it, or its default host is
/// another tenant's. Never one of `tried`; after two of those only random
/// digits, so many creates of one name do not meet again.
async fn free_slug(
    registry: &Pool,
    name: &str,
    host: HostFrom,
    tried: &[String],
) -> Result<String, TenancyError> {
    let base = slug_from_name(name);
    let numbered: u32 = if tried.len() < 2 { 99 } else { 0 };
    first_free_slug(&base, numbered, |slug| async move {
        Ok(tried.contains(&slug) || slug_taken(registry, slug, host).await?)
    })
    .await
}

async fn first_free_slug<F, Fut>(
    base: &str,
    numbered: u32,
    taken: F,
) -> Result<String, TenancyError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<bool, TenancyError>>,
{
    let random = (0..5).map(|_| format!("{base}-{}", crate::crypto::random::random_hex(4)));
    crate::text::first_untaken(
        crate::text::numbered_slugs(base, numbered).chain(random),
        taken,
    )
    .await?
    .ok_or_else(|| {
        TenancyError::Naming(super::error::NamingError::SlugsTaken {
            base: base.to_owned(),
        })
    })
}

/// Whether a new tenant may not take `slug`.
async fn slug_taken(registry: &Pool, slug: String, host: HostFrom) -> Result<bool, TenancyError> {
    let recorded = !records_of(registry, &slug).await?.is_empty();
    Ok(recorded || slug_in_use(registry, &slug, host).await?)
}

async fn records_of(
    registry: &Pool,
    slug: &str,
) -> Result<Vec<super::TenantDatabase>, crate::sql::ExecError> {
    use crate::sql::FetcherPool as _;
    super::TenantDatabase::objects()
        .where_(super::TenantDatabase::org_slug.eq(slug.to_owned()))
        .fetch(registry)
        .await
}

/// Whether the run that had `slug` before may not have it back. A record
/// with no live tenant is what that run left: the new run reclaims it.
#[cfg(feature = "webhook")]
pub(crate) async fn slug_lost(
    registry: &Pool,
    slug: &str,
    host: HostFrom,
) -> Result<bool, TenancyError> {
    for record in records_of(registry, slug).await? {
        if record.live_org(registry).await?.is_some() {
            return Ok(true);
        }
    }
    slug_in_use(registry, slug, host).await
}

/// Whether a tenant or an open run has `slug` or its default host, or a
/// rule refuses it.
async fn slug_in_use(registry: &Pool, slug: &str, host: HostFrom) -> Result<bool, TenancyError> {
    if super::provision::validate_slug_for_new(slug).is_err() {
        return Ok(true);
    }
    let org = Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .first(registry)
        .await?;
    if org.is_some() {
        return Ok(true);
    }
    Ok(host.taken(registry, slug).await?
        || super::provision_store::slug_has_open_run(registry, slug).await?)
}

// ---------------------------------------------------------------- names

/// The name a saved server gives a new tenant's database.
///
/// Text is `[a-z0-9_-]`. Placeholders:
///
/// | Placeholder | Becomes |
/// |---|---|
/// | `{slug}` | the tenant's slug |
/// | `{slug_underscored}` | the slug with `-` as `_` |
/// | `{random:N}` | N lowercase hex digits, 1 to 32 |
///
/// The rendered name must be a legal database name (at most 63
/// characters, a letter or digit at each end). When `[tenancy.schema_aliases]`
/// is installed it must also match its pattern; provisioning checks both
/// before it creates anything.
///
/// ```
/// use rustango::tenancy::provision_hooks::DatabaseNameTemplate;
/// let t = DatabaseNameTemplate::parse("app_{random:12}_web").unwrap();
/// let name = t.render("acme");
/// assert_eq!(name.len(), "app__web".len() + 12);
/// assert!(DatabaseNameTemplate::parse("App_{nope}").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseNameTemplate {
    source: String,
    parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(String),
    Slug,
    SlugUnderscored,
    Random(usize),
}

impl DatabaseNameTemplate {
    /// Check `template`.
    ///
    /// # Errors
    /// An unknown placeholder, a `{random:N}` outside 1 to 32, a character
    /// a database name cannot hold, or no text at all.
    pub fn parse(template: &str) -> Result<Self, TemplateError> {
        let bad = |what| TemplateError {
            template: template.to_owned(),
            what,
        };
        let mut parts = Vec::new();
        let mut rest = template;
        while !rest.is_empty() {
            let Some(open) = rest.find('{') else {
                parts.push(Part::Text(rest.to_owned()));
                break;
            };
            if open > 0 {
                parts.push(Part::Text(rest[..open].to_owned()));
            }
            let after = &rest[open + 1..];
            let close = after
                .find('}')
                .ok_or_else(|| bad(TemplateFault::Unclosed))?;
            let name = &after[..close];
            parts.push(match name {
                "slug" => Part::Slug,
                "slug_underscored" => Part::SlugUnderscored,
                _ => match name.strip_prefix("random:").map(str::parse::<usize>) {
                    Some(Ok(n)) if (1..=32).contains(&n) => Part::Random(n),
                    Some(_) => return Err(bad(TemplateFault::RandomLength(name.to_owned()))),
                    None => return Err(bad(TemplateFault::UnknownPlaceholder(name.to_owned()))),
                },
            });
            rest = &after[close + 1..];
        }
        for part in &parts {
            if let Part::Text(t) = part {
                let legal =
                    |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
                if let Some(c) = t.chars().find(|c| !legal(*c)) {
                    return Err(bad(TemplateFault::BadCharacter(c)));
                }
            }
        }
        if parts.is_empty() {
            return Err(bad(TemplateFault::Empty));
        }
        Ok(Self {
            source: template.to_owned(),
            parts,
        })
    }

    /// The template as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Whether each render is new, so a taken name can be drawn again.
    #[must_use]
    pub fn is_random(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, Part::Random(_)))
    }

    /// The name for the tenant `slug`, with fresh random digits.
    #[must_use]
    pub fn render(&self, slug: &str) -> String {
        self.render_with(slug, &mut crate::crypto::random::random_hex)
    }

    fn render_with(&self, slug: &str, random: &mut dyn FnMut(usize) -> String) -> String {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Text(t) => out.push_str(t),
                Part::Slug => out.push_str(slug),
                Part::SlugUnderscored => out.push_str(&slug.replace('-', "_")),
                Part::Random(n) => out.push_str(&random(*n)),
            }
        }
        out
    }
}

/// A database name template that does not parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("database name template `{template}`: {what}")]
#[non_exhaustive]
pub struct TemplateError {
    pub template: String,
    pub what: TemplateFault,
}

/// What is wrong with a [`TemplateError`]'s template.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TemplateFault {
    #[error("it is empty")]
    Empty,
    #[error("it has an open `{{`")]
    Unclosed,
    #[error("`{{{0}}}` needs 1 to 32 digits")]
    RandomLength(String),
    #[error("unknown placeholder `{{{0}}}`; use {{slug}}, {{slug_underscored}} or {{random:N}}")]
    UnknownPlaceholder(String),
    #[error("it holds `{0}`; a database name holds lowercase letters, digits, `_` and `-`")]
    BadCharacter(char),
}

impl std::str::FromStr for DatabaseNameTemplate {
    type Err = TemplateError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl std::fmt::Display for DatabaseNameTemplate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.source)
    }
}

/// Check a new tenant database's name: legal, and matched by the
/// `[tenancy.schema_aliases]` pattern when one is installed.
///
/// # Errors
/// What is wrong with it, for the operator.
pub(crate) fn check_database_name(name: &str) -> Result<DatabaseName, String> {
    check_database_name_with(
        name,
        crate::sql::schema_alias::schema_alias_rule().as_deref(),
    )
}

/// [`check_database_name`] against `rule` rather than the installed one.
fn check_database_name_with(
    name: &str,
    rule: Option<&crate::sql::schema_alias::SchemaAliasRule>,
) -> Result<DatabaseName, String> {
    let db = DatabaseName::new(name).map_err(|e| e.to_string())?;
    if let Some(rule) = rule {
        if !rule.matches(name) {
            return Err(format!(
                "database name `{name}` does not match the [tenancy.schema_aliases] pattern \
                 `{}`; set [tenancy.provision] database_name so new names match it",
                rule.source()
            ));
        }
    }
    Ok(db)
}

/// How the database of a tenant on a saved server is named.
#[derive(Clone)]
pub(crate) enum NameRule {
    Template(DatabaseNameTemplate),
    Code(Arc<dyn Fn(&super::provision::ProvisionRequest) -> String + Send + Sync>),
}

impl NameRule {
    fn render(&self, request: &super::provision::ProvisionRequest) -> String {
        match self {
            Self::Template(t) => t.render(&request.slug),
            Self::Code(f) => f(request),
        }
    }

    fn is_random(&self) -> bool {
        match self {
            Self::Template(t) => t.is_random(),
            // A closure may draw anew each call; asking again is harmless.
            Self::Code(_) => true,
        }
    }
}

/// `[tenancy.provision]` as `Cli::with_settings` recorded it.
#[derive(Default)]
struct Recorded {
    database_name: Option<DatabaseNameTemplate>,
    default_server: Option<String>,
}

static RECORDED: std::sync::RwLock<Option<Recorded>> = std::sync::RwLock::new(None);

/// Record `[tenancy.provision]` for this process.
///
/// # Errors
/// A database name template that does not parse.
#[cfg(all(feature = "manage", feature = "config"))]
pub(crate) fn set_provision_settings(
    database_name: Option<&str>,
    default_server: Option<&str>,
) -> Result<(), String> {
    let database_name = database_name
        .map(DatabaseNameTemplate::parse)
        .transpose()
        .map_err(|e| format!("[tenancy.provision] database_name: {e}"))?;
    *RECORDED
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Recorded {
        database_name,
        default_server: default_server
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    });
    Ok(())
}

/// Forget [`set_provision_settings`], for tests.
#[cfg(test)]
pub(crate) fn reset_provision_settings() {
    *RECORDED
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

fn recorded_template() -> Option<DatabaseNameTemplate> {
    RECORDED
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|r| r.database_name.clone())
}

/// `[tenancy.provision] default_server`.
pub(crate) fn default_server_setting() -> Option<String> {
    RECORDED
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|r| r.default_server.clone())
}

/// How many fresh names a random rule may draw before a run gives up.
pub(crate) const NAME_TRIES: usize = 5;

// ---------------------------------------------------------------- hooks

type Hook<A, T> = Arc<dyn Fn(A) -> HookFuture<T> + Send + Sync>;

/// The hooks and rules one [`TenantPools`](super::TenantPools) carries.
#[derive(Clone, Default)]
pub(crate) struct ProvisionHooks {
    provisioned: Vec<Hook<ProvisionContext, ()>>,
    purged: Vec<Hook<TenantPurged, ()>>,
    first_admin: Option<Hook<FirstAdminRequest, AppAdmin>>,
    status: Option<Hook<StatusRequest, Vec<StatusLine>>>,
    database_name: Option<NameRule>,
}

impl ProvisionHooks {
    pub(crate) fn push_provisioned<F, Fut>(&mut self, hook: F)
    where
        F: Fn(ProvisionContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), HookError>> + Send + 'static,
    {
        self.provisioned.push(Arc::new(move |c| Box::pin(hook(c))));
    }

    pub(crate) fn push_purged<F, Fut>(&mut self, hook: F)
    where
        F: Fn(TenantPurged) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), HookError>> + Send + 'static,
    {
        self.purged.push(Arc::new(move |p| Box::pin(hook(p))));
    }

    pub(crate) fn set_first_admin<F, Fut>(&mut self, hook: F)
    where
        F: Fn(FirstAdminRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<AppAdmin, HookError>> + Send + 'static,
    {
        self.first_admin = Some(Arc::new(move |r| Box::pin(hook(r))));
    }

    pub(crate) fn set_status<F, Fut>(&mut self, hook: F)
    where
        F: Fn(StatusRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<StatusLine>, HookError>> + Send + 'static,
    {
        self.status = Some(Arc::new(move |r| Box::pin(hook(r))));
    }

    pub(crate) fn set_database_name(&mut self, rule: NameRule) {
        self.database_name = Some(rule);
    }

    /// Add `other`'s hooks after these; its single hooks and rule win.
    pub(crate) fn extend(&mut self, other: &Self) {
        self.provisioned.extend(other.provisioned.iter().cloned());
        self.purged.extend(other.purged.iter().cloned());
        if other.first_admin.is_some() {
            self.first_admin.clone_from(&other.first_admin);
        }
        if other.status.is_some() {
            self.status.clone_from(&other.status);
        }
        if other.database_name.is_some() {
            self.database_name.clone_from(&other.database_name);
        }
    }

    #[cfg(feature = "manage")]
    pub(crate) fn is_empty(&self) -> bool {
        self.provisioned.is_empty()
            && self.purged.is_empty()
            && self.first_admin.is_none()
            && self.status.is_none()
            && self.database_name.is_none()
    }

    pub(crate) fn has_setup(&self) -> bool {
        !self.provisioned.is_empty()
    }

    pub(crate) fn has_first_admin(&self) -> bool {
        self.first_admin.is_some()
    }

    pub(crate) fn has_purged(&self) -> bool {
        !self.purged.is_empty()
    }

    pub(crate) fn has_status(&self) -> bool {
        self.status.is_some()
    }

    /// The rule a new database is named by: code, else the setting.
    fn name_rule(&self) -> Option<NameRule> {
        self.database_name
            .clone()
            .or_else(|| recorded_template().map(NameRule::Template))
    }

    /// The database name for `request` on a saved server, and whether
    /// asking again may give another: the request's own, the rule's, else
    /// the slug.
    pub(crate) fn database_name_for(
        &self,
        request: &super::provision::ProvisionRequest,
    ) -> (String, bool) {
        if let Some(name) = &request.database_name {
            return (name.clone(), false);
        }
        match self.name_rule() {
            Some(rule) => (rule.render(request), rule.is_random()),
            None => (request.slug.clone(), false),
        }
    }

    /// The template, for a form to show; `None` for a code rule or none.
    pub(crate) fn template_text(&self) -> Option<String> {
        match self.name_rule() {
            Some(NameRule::Template(t)) => Some(t.as_str().to_owned()),
            Some(NameRule::Code(_)) => Some("(set by the app)".to_owned()),
            None => None,
        }
    }

    /// Run every setup hook on `ctx`, in order. The first failure or panic
    /// stops them.
    pub(crate) async fn run_provisioned(&self, ctx: &ProvisionContext) -> Result<(), String> {
        for hook in &self.provisioned {
            let c = ctx.clone();
            run_one(async move { hook(c).await }).await?;
        }
        Ok(())
    }

    /// Run every purge hook. The first failure or panic stops them.
    pub(crate) async fn run_purged(&self, purged: &TenantPurged) -> Result<(), String> {
        for hook in &self.purged {
            let p = purged.clone();
            run_one(async move { hook(p).await }).await?;
        }
        Ok(())
    }

    /// The app's first admin, or `None` when the app makes none.
    pub(crate) async fn first_admin(
        &self,
        request: FirstAdminRequest,
    ) -> Option<Result<AppAdmin, String>> {
        let hook = self.first_admin.as_ref()?;
        Some(run_one(async move { hook(request).await }).await)
    }

    /// The status lines, or `None` without a status hook.
    pub(crate) async fn status(
        &self,
        request: StatusRequest,
    ) -> Option<Result<Vec<StatusLine>, String>> {
        let hook = self.status.as_ref()?;
        Some(run_one(async move { hook(request).await }).await)
    }
}

/// Await `fut`, turning an error or a panic into its text.
async fn run_one<T>(fut: impl Future<Output = Result<T, HookError>>) -> Result<T, String> {
    match crate::panic_guard::catch_unwind(fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(crate::error::display_chain(&*e).to_string()),
        Err(p) => Err(format!(
            "it panicked: {}",
            crate::panic_guard::panic_message(&*p)
        )),
    }
}

/// One step a setup hook reports, for the run's log.
#[derive(Debug)]
pub(crate) struct HookEvent {
    /// The wire name: `app:<name>`, or a provisioning step's.
    pub(crate) step: String,
    pub(crate) status: StepStatus,
    /// Operator-safe text: validated names only.
    pub(crate) text: String,
    /// The cause of a failure, logged and withheld from the run.
    pub(crate) cause: Option<String>,
}

/// An app step's name: `[a-z0-9_]`, 1 to 28 characters, so `app:<name>`
/// fits the event's step column.
fn check_step_name(name: &str) -> Result<(), HookError> {
    let legal = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    if name.is_empty() || name.len() > 28 || !name.bytes().all(legal) {
        return Err(
            format!("step name `{name}` must be 1 to 28 lowercase letters, digits or `_`").into(),
        );
    }
    Ok(())
}

type Undo = Box<dyn FnOnce() -> HookFuture<()> + Send>;

/// The saved server a tenant's database was made on, so a hook can make
/// more databases there for the same login.
#[derive(Clone)]
pub(crate) struct ServerAccess {
    pub(crate) server: super::DbServer,
    pub(crate) login: Option<crate::sql::Login>,
    /// The tenant's own database.
    pub(crate) own: String,
}

/// A tenant being set up: what an
/// [`on_tenant_provisioned`](super::TenantPools::on_tenant_provisioned)
/// hook gets.
///
/// Its steps show in the run's log as they happen. What it makes outside
/// rustango it registers with [`Self::on_rollback`], so a later failure
/// undoes it. Databases made with [`Self::create_database`] are recorded,
/// dropped by a rollback and by a purge.
#[derive(Clone)]
pub struct ProvisionContext {
    inner: Arc<Inner>,
}

struct Inner {
    org: Org,
    pool: Pool,
    registry: Pool,
    urls: super::pools::TenantUrls,
    first_admin: Option<FirstAdmin>,
    rerun: bool,
    server: Option<ServerAccess>,
    tenant_url: Option<String>,
    events: tokio::sync::mpsc::UnboundedSender<HookEvent>,
    undo: Mutex<Vec<Undo>>,
    /// Held for reading by each running [`ProvisionContext::create_database`].
    creating: Arc<tokio::sync::RwLock<()>>,
}

impl std::fmt::Debug for ProvisionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvisionContext")
            .field("slug", &self.inner.org.slug)
            .field("rerun", &self.inner.rerun)
            .finish_non_exhaustive()
    }
}

/// Everything [`ProvisionContext`] is built from.
pub(crate) struct ContextParts {
    pub(crate) org: Org,
    pub(crate) pool: Pool,
    pub(crate) registry: Pool,
    pub(crate) urls: super::pools::TenantUrls,
    pub(crate) first_admin: Option<FirstAdmin>,
    pub(crate) rerun: bool,
    pub(crate) server: Option<ServerAccess>,
    pub(crate) tenant_url: Option<String>,
}

/// How long a run waits for a create its hook gave up on.
const CREATE_SETTLES_WITHIN: std::time::Duration = std::time::Duration::from_secs(300);

impl ProvisionContext {
    pub(crate) fn new(
        parts: ContextParts,
    ) -> (Self, tokio::sync::mpsc::UnboundedReceiver<HookEvent>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = Self {
            inner: Arc::new(Inner {
                org: parts.org,
                pool: parts.pool,
                registry: parts.registry,
                urls: parts.urls,
                first_admin: parts.first_admin,
                rerun: parts.rerun,
                server: parts.server,
                tenant_url: parts.tenant_url,
                events: tx,
                undo: Mutex::new(Vec::new()),
                creating: Arc::default(),
            }),
        };
        (ctx, rx)
    }

    /// The tenant. Not active yet during a provisioning run.
    #[must_use]
    pub fn org(&self) -> &Org {
        &self.inner.org
    }

    /// The tenant's own schema or database, migrated.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.inner.pool
    }

    /// The first admin the run was asked for, if any: already made by
    /// rustango, or by an [`on_first_admin`](super::TenantPools::on_first_admin) hook.
    #[must_use]
    pub fn first_admin(&self) -> Option<&FirstAdmin> {
        self.inner.first_admin.as_ref()
    }

    /// `true` when an operator asked to run the setup again on a live
    /// tenant, or a failed run is resumed. Hooks must change nothing that
    /// is already right.
    #[must_use]
    pub fn is_rerun(&self) -> bool {
        self.inner.rerun
    }

    /// The tenant's own database name on its saved server; `None` when it
    /// was not made on one.
    #[must_use]
    pub fn database_name(&self) -> Option<&str> {
        self.inner.server.as_ref().map(|s| s.own.as_str())
    }

    /// Run `step` as one line of the run's log, `app:<name>`: started, then
    /// ok or failed. `name` is 1 to 28 lowercase letters, digits or `_`.
    /// A failure's text is logged on the server; the run shows a reference.
    ///
    /// # Errors
    /// A bad name, or `step`'s own error.
    pub async fn step<T, F>(&self, name: &str, step: F) -> Result<T, HookError>
    where
        F: Future<Output = Result<T, HookError>>,
    {
        check_step_name(name)?;
        let wire = format!("app:{name}");
        self.emit(&wire, StepStatus::Started, String::new(), None);
        match step.await {
            Ok(v) => {
                self.emit(&wire, StepStatus::Ok, String::new(), None);
                Ok(v)
            }
            Err(e) => {
                let cause = crate::error::display_chain(&*e).to_string();
                self.emit(
                    &wire,
                    StepStatus::Failed(cause.clone()),
                    String::new(),
                    Some(cause),
                );
                Err(e)
            }
        }
    }

    /// Register `undo`, run if this run fails after the hook made
    /// something: a queue, a bucket, a row in another service. Undos run
    /// newest first; one that fails is logged and the rest still run.
    pub fn on_rollback<F, Fut>(&self, undo: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), HookError>> + Send + 'static,
    {
        self.inner
            .undo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Box::new(move || Box::pin(undo())));
    }

    /// Create database `name` on the tenant's saved server and grant the
    /// tenant's login all rights on it. Returns the name.
    ///
    /// `name` may hold `{own}` (the tenant's database), `{slug}`, and the
    /// named captures of the `[tenancy.schema_aliases]` pattern, such as
    /// `{prefix}_extra`.
    ///
    /// The database is recorded with the tenant: a rollback of this run and
    /// a purge drop it. Asking again for a database this tenant already has
    /// grants the rights again and returns it, or makes it again when it is
    /// gone, so a rerun is safe.
    ///
    /// # Errors
    /// The tenant was not made on a saved server, the name is bad or taken,
    /// or the server refused.
    pub async fn create_database(&self, name: &str) -> Result<String, HookError> {
        let access = self.inner.server.as_ref().ok_or(
            "this tenant's database was not made on a saved server, so no other can be made there",
        )?;
        let rendered = self.render_name(name, &access.own)?;
        let db = DatabaseName::new(rendered.as_str()).map_err(|e| e.to_string())?;
        if rendered == access.own {
            return Err(format!("`{rendered}` is the tenant's own database").into());
        }
        let step = super::provision::ProvisionStep::AppDatabase.as_str();
        self.emit(step, StepStatus::Started, String::new(), None);
        match self.create_to_the_end(&db).await {
            Ok(made) => {
                let what = if made { "created" } else { "already there" };
                self.emit(
                    step,
                    StepStatus::Ok,
                    format!("{what}: database `{db}`"),
                    None,
                );
                Ok(rendered)
            }
            Err(e) => {
                let cause = e.to_string();
                self.emit(
                    step,
                    StepStatus::Failed(cause.clone()),
                    format!("could not create database `{db}`"),
                    Some(cause),
                );
                Err(e)
            }
        }
    }

    /// The URL of `database` on the tenant's server, signed in as the
    /// tenant's login and tagged as its pools are, so a purge or rollback
    /// ends sessions opened with it. Holds a password: never log or show
    /// it. `None` when the tenant has no URL of its own (schema mode), or
    /// its URL names the server in the query, as a socket or `?host=` does.
    #[must_use]
    pub fn database_url(&self, database: &str) -> Option<String> {
        let url = self.inner.tenant_url.as_deref()?;
        let url = super::provision::tenant_url_on_registry_server(url, database)?;
        // Tagged as the tenant's pools are, so a purge may end its sessions.
        Some(super::pools::tag_org_url(&self.inner.org, &url).into_owned())
    }

    fn render_name(&self, name: &str, own: &str) -> Result<String, HookError> {
        let mut values: BTreeMap<String, String> = crate::sql::schema_alias::schema_alias_rule()
            .and_then(|r| r.captures(own))
            .unwrap_or_default();
        values.insert("own".to_owned(), own.to_owned());
        values.insert("slug".to_owned(), self.inner.org.slug.clone());
        let mut out = String::new();
        let mut rest = name;
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            let close = after
                .find('}')
                .ok_or_else(|| format!("database name `{name}` has an open `{{`"))?;
            let key = &after[..close];
            let value = values
                .get(key)
                .ok_or_else(|| format!("database name `{name}`: no value for `{{{key}}}`"))?;
            out.push_str(value);
            rest = &after[close + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// [`Self::create_inner`] in a task of its own: a hook may give up on it
    /// (a timeout, a `try_join!`) while the server goes on creating.
    /// [`Self::take_undos`] waits for it.
    async fn create_to_the_end(&self, db: &DatabaseName) -> Result<bool, HookError> {
        let busy = Arc::clone(&self.inner.creating).read_owned().await;
        let (ctx, db) = (self.clone(), db.clone());
        tokio::spawn(async move {
            let _busy = busy;
            match &ctx.inner.server {
                Some(access) => ctx.create_inner(access, &db).await,
                None => Err("the tenant has no saved server".into()),
            }
        })
        .await?
    }

    /// `true` when this call made it, `false` when the tenant had it.
    async fn create_inner(
        &self,
        access: &ServerAccess,
        db: &DatabaseName,
    ) -> Result<bool, HookError> {
        let admin = access
            .server
            .connect(super::db_server::ADMIN_CONNECT_TIMEOUT)
            .await?;
        // As the tenant's own database; a fallback is logged there.
        let registry = &self.inner.registry;
        let (collation, _) =
            super::provision::collation_for(&admin, registry, &access.server.name).await;
        let admin = admin.with_collation(collation);
        let done = self.create_as(&admin, access, db).await;
        admin.close().await;
        done
    }

    async fn create_as(
        &self,
        admin: &super::server_admin::ServerAdmin,
        access: &ServerAccess,
        db: &DatabaseName,
    ) -> Result<bool, HookError> {
        use super::server_admin::TenantDbError as E;
        let registry = &self.inner.registry;
        let org_id = self.inner.org.id.require()?;
        let server = &access.server.name;
        let existing = super::TenantDatabase::objects()
            .where_(super::TenantDatabase::server_name.eq(server.clone()))
            .where_(super::TenantDatabase::database_name.eq(db.to_string()))
            .first(registry)
            .await?;
        let (record, again) = match existing {
            Some(r) if r.org_id == Some(org_id) && r.made_by_app => (r, true),
            other => {
                // Refused while its tenant lives; else a dead run's, dropped.
                if let Some(left) = other {
                    super::provision::reclaim_record(admin, &access.server, left, &self.inner.urls)
                        .await?
                        .or_refuse(db)?;
                }
                (self.record_database(access, db, org_id).await?, false)
            }
        };
        if admin.database_exists(db).await? {
            if record.created {
                // The create that made it may have failed at its grant.
                admin.grant_app_database(db, access.login.as_ref()).await?;
                return Ok(false);
            }
            if !again {
                forget_record(registry, &record).await;
                return Err(E::DatabaseExists(db.clone()).into());
            }
            return Err(format!(
                "a setup was interrupted while creating database `{db}`, and a database of that \
                 name is on server `{server}` that may not be rustango's; drop it there if \
                 nothing uses it, then run the setup again"
            )
            .into());
        }
        if record.created {
            // Gone: until this create succeeds, one of that name is not ours.
            set_created(registry, &record, false).await?;
        }
        let made = admin.create_app_database(db, access.login.as_ref()).await;
        match made {
            Ok(()) => {}
            // The database may be there: keep the record as made, so the
            // undo or a purge drops it.
            Err(e @ E::RollbackFailed { .. }) => {
                self.undo_database(access, db, &record, org_id);
                set_created(registry, &record, true).await?;
                return Err(e.into());
            }
            // Someone else was quicker: a first ask leaves no record.
            Err(e @ E::DatabaseExists(_)) if again => return Err(e.into()),
            Err(e) => {
                forget_record(registry, &record).await;
                return Err(e.into());
            }
        }
        // The undo first: a failed registry write below must not leave a
        // database nothing drops.
        self.undo_database(access, db, &record, org_id);
        set_created(registry, &record, true).await?;
        Ok(true)
    }

    /// Record `db` before its create, under the tenant row's lock: a storage
    /// move holds that row while it deletes the tenant's own record.
    async fn record_database(
        &self,
        access: &ServerAccess,
        db: &DatabaseName,
        org_id: i64,
    ) -> Result<super::TenantDatabase, HookError> {
        use crate::sql::FetcherTx as _;
        let mut tx = crate::sql::own_transaction(&self.inner.registry).await?;
        Org::objects()
            .where_(Org::id.eq(org_id))
            .select_for_update()
            .fetch_tx(&mut tx)
            .await?;
        let own = super::TenantDatabase::objects()
            .where_(super::TenantDatabase::server_name.eq(access.server.name.clone()))
            .where_(super::TenantDatabase::database_name.eq(access.own.clone()))
            .where_(super::TenantDatabase::made_by_app.eq(false))
            .fetch_tx(&mut tx)
            .await?;
        if own.is_empty() {
            tx.rollback().await?;
            return Err(
                "the tenant's own database is no longer on its saved server; it was moved".into(),
            );
        }
        let mut record = super::TenantDatabase::new(
            self.inner.org.slug.clone(),
            access.server.name.clone(),
            db.to_string(),
        );
        record.org_id = Some(org_id);
        record.made_by_app = true;
        record.insert_tx(&mut tx).await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Undo a create: drop the database, then its record.
    fn undo_database(
        &self,
        access: &ServerAccess,
        db: &DatabaseName,
        record: &super::TenantDatabase,
        org_id: i64,
    ) {
        let server = access.server.clone();
        let slug = self.inner.org.slug.clone();
        let tag = super::pools::tenant_session_tag(org_id);
        let registry = self.inner.registry.clone();
        let (name, record) = (db.clone(), record.clone());
        self.on_rollback(move || async move {
            let admin = server
                .connect(super::db_server::ADMIN_CONNECT_TIMEOUT)
                .await?;
            let admin = super::decommission::DropAdmin::of(&slug, admin)?;
            let dropped = admin.drop_app_database(&name, &tag).await;
            admin.close().await;
            dropped?;
            record.delete(&registry).await?;
            Ok(())
        });
    }

    fn emit(&self, step: &str, status: StepStatus, text: String, cause: Option<String>) {
        let _ = self.inner.events.send(HookEvent {
            step: step.to_owned(),
            status,
            text,
            cause,
        });
    }

    /// Take the undos registered so far, newest first, with those of a
    /// database still being created.
    pub(crate) async fn take_undos(&self) -> Vec<Undo> {
        let running = tokio::time::timeout(CREATE_SETTLES_WITHIN, self.inner.creating.write());
        if running.await.is_err() {
            tracing::error!(target: "rustango::tenancy::provision", org = %self.inner.org.slug, "the server is still creating a database the setup asked for; it is recorded, but this run cannot undo it");
        }
        let mut undo = std::mem::take(
            &mut *self
                .inner
                .undo
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        undo.reverse();
        undo
    }

    /// Forget the undos: the run kept what the hooks made.
    pub(crate) async fn keep(&self) {
        drop(self.take_undos().await);
    }
}

/// Set `created` on an app database's record.
async fn set_created(
    registry: &Pool,
    record: &super::TenantDatabase,
    created: bool,
) -> Result<(), HookError> {
    use crate::sql::UpdaterPool as _;
    super::TenantDatabase::objects()
        .where_(super::TenantDatabase::id.eq(record.id.require()?))
        .update()
        .set("created", created)
        .execute(registry)
        .await?;
    Ok(())
}

/// Delete the record of a database that was not made. A record left
/// behind is `created = false`, which a purge deletes without a drop.
async fn forget_record(registry: &Pool, record: &super::TenantDatabase) {
    if let Err(e) = record.delete(registry).await {
        tracing::warn!(target: "rustango::tenancy::provision", database = %record.database_name, error = %e, "could not delete an app database's record");
    }
}

/// Run `undos` in order; return how many failed. Each failure is logged.
pub(crate) async fn run_undos(slug: &str, undos: Vec<Undo>) -> usize {
    let mut failed = 0;
    for undo in undos {
        if let Err(why) = run_one(undo()).await {
            failed += 1;
            tracing::error!(target: "rustango::tenancy::provision", org = slug, error = %why, "an app's undo failed");
        }
    }
    failed
}

/// A tenant being purged: what an
/// [`on_tenant_purged`](super::TenantPools::on_tenant_purged) hook gets.
/// It runs after the tenant stops serving, on every pod, and before its
/// storage goes. A purge that stopped later and is run again calls it again:
/// then the storage may be gone, so expect [`Self::pool`] to be `None`.
#[derive(Clone)]
#[non_exhaustive]
pub struct TenantPurged {
    org: Org,
    pool: Option<Pool>,
}

impl TenantPurged {
    pub(crate) fn new(org: Org, pool: Option<Pool>) -> Self {
        Self { org, pool }
    }

    /// The tenant. Inactive by now.
    #[must_use]
    pub fn org(&self) -> &Org {
        &self.org
    }

    /// The tenant's schema or database. `None` when it could not be opened,
    /// or when an earlier purge of this tenant already dropped it.
    #[must_use]
    pub fn pool(&self) -> Option<&Pool> {
        self.pool.as_ref()
    }
}

impl std::fmt::Debug for TenantPurged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantPurged")
            .field("slug", &self.org.slug)
            .finish_non_exhaustive()
    }
}

/// The first admin a run was asked for: what an
/// [`on_first_admin`](super::TenantPools::on_first_admin) hook gets.
#[derive(Clone)]
#[non_exhaustive]
pub struct FirstAdminRequest {
    org: Org,
    pool: Pool,
    admin: FirstAdmin,
    rerun: bool,
}

impl FirstAdminRequest {
    pub(crate) fn new(org: Org, pool: Pool, admin: FirstAdmin, rerun: bool) -> Self {
        Self {
            org,
            pool,
            admin,
            rerun,
        }
    }

    /// `true` when a failed run is resumed: the admin may be there
    /// already. Return it rather than make a second.
    #[must_use]
    pub fn is_rerun(&self) -> bool {
        self.rerun
    }

    /// The tenant, not active yet.
    #[must_use]
    pub fn org(&self) -> &Org {
        &self.org
    }

    /// The tenant's own schema or database, migrated.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Who to make: their email and username.
    #[must_use]
    pub fn admin(&self) -> &FirstAdmin {
        &self.admin
    }
}

impl std::fmt::Debug for FirstAdminRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FirstAdminRequest")
            .field("slug", &self.org.slug)
            .field("admin", &self.admin)
            .field("rerun", &self.rerun)
            .finish_non_exhaustive()
    }
}

/// The admin an app made: its id, and the link that lets them set a
/// password. Mailed or shown once, as rustango's own link is. With no link
/// the app hands it over itself.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct AppAdmin {
    pub(crate) user_id: Option<i64>,
    pub(crate) link: Option<SetPasswordLink>,
}

impl AppAdmin {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The admin's id in the app's table, for the audit log.
    #[must_use]
    pub fn user_id(mut self, id: i64) -> Self {
        self.user_id = Some(id);
        self
    }

    /// The link the admin opens to set a password. Never logged or stored.
    #[must_use]
    pub fn set_password_link(mut self, link: impl Into<String>) -> Self {
        self.link = Some(SetPasswordLink::new(link.into()));
        self
    }
}

impl std::fmt::Debug for AppAdmin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppAdmin")
            .field("user_id", &self.user_id)
            .field("link", &self.link)
            .finish()
    }
}

/// A tenant whose console page is open: what a
/// [`tenant_status`](super::TenantPools::tenant_status) hook gets.
#[derive(Clone)]
#[non_exhaustive]
pub struct StatusRequest {
    org: Org,
    pool: Option<Pool>,
}

impl StatusRequest {
    pub(crate) fn new(org: Org, pool: Option<Pool>) -> Self {
        Self { org, pool }
    }

    #[must_use]
    pub fn org(&self) -> &Org {
        &self.org
    }

    /// The tenant's schema or database; `None` when it could not be opened.
    #[must_use]
    pub fn pool(&self) -> Option<&Pool> {
        self.pool.as_ref()
    }
}

impl std::fmt::Debug for StatusRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusRequest")
            .field("slug", &self.org.slug)
            .finish_non_exhaustive()
    }
}

/// One line of a tenant's status panel: a label and a value, both shown
/// as text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct StatusLine {
    pub label: String,
    pub value: String,
}

impl StatusLine {
    #[must_use]
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slug_folds_accents_and_punctuation() {
        assert_eq!(slug_from_name("Acme"), "acme");
        assert_eq!(slug_from_name("Café Zürich GmbH"), "cafe-zurich-gmbh");
        assert_eq!(slug_from_name("Ærø Straße"), "aero-strasse");
        assert_eq!(slug_from_name("Łódź — 2024!"), "lodz-2024");
        assert_eq!(slug_from_name("  --Hello__World--  "), "hello-world");
        assert_eq!(slug_from_name("Київ Ltd"), "kiiv-ltd");
        assert_eq!(slug_from_name("Αθήνα"), "athina");
        assert_eq!(slug_from_name("東京"), "tenant");
        assert_eq!(slug_from_name(""), "tenant");
    }

    #[test]
    fn a_slug_folds_decomposed_and_vietnamese_and_dotted_letters() {
        // `e` plus a combining acute, as macOS file names and some forms send it.
        assert_eq!(slug_from_name("Cafe\u{301} Bar"), "cafe-bar");
        assert_eq!(slug_from_name("Hồ Chí Minh"), "ho-chi-minh");
        assert_eq!(slug_from_name("İstanbul"), "istanbul");
        assert_eq!(slug_from_name("Αθη\u{301}να"), "athina");
    }

    #[test]
    fn a_slug_with_a_reserved_name_is_refused_for_new_tenants() {
        for reserved in ["public", "postgres", "template1", "mysql", "sys"] {
            assert!(
                super::super::provision::validate_slug_for_new(reserved).is_err(),
                "{reserved}"
            );
        }
        assert!(super::super::provision::validate_slug_for_new("acme").is_ok());
    }

    #[test]
    fn a_long_name_gives_a_slug_with_room_for_a_suffix() {
        let s = slug_from_name(&"word ".repeat(40));
        assert!(s.len() <= SLUG_BASE_MAX, "{s}");
        assert!(!s.ends_with('-'));
        let with_suffix = format!("{s}-99");
        assert!(with_suffix.len() <= 63);
    }

    #[test]
    fn every_made_slug_passes_the_slug_rule() {
        for name in [
            "Acme",
            "Ørsted & Søn",
            "x",
            "9 lives",
            "ÉCOLE",
            "a-b",
            &"ü".repeat(100),
        ] {
            let slug = slug_from_name(name);
            assert!(
                super::super::provision::is_legal_slug(&slug),
                "{name} -> {slug}"
            );
        }
    }

    #[tokio::test]
    async fn a_taken_slug_gets_the_next_number() {
        let taken = ["acme", "acme-2"];
        let free = first_free_slug(
            "acme",
            99,
            |s| async move { Ok(taken.contains(&s.as_str())) },
        )
        .await
        .unwrap();
        assert_eq!(free, "acme-3");
        let free = first_free_slug("solo", 99, |_| async { Ok(false) })
            .await
            .unwrap();
        assert_eq!(free, "solo");
    }

    #[tokio::test]
    async fn after_ninety_nine_a_random_suffix_is_tried() {
        let free = first_free_slug("busy", 99, |s| async move {
            Ok(!s.starts_with("busy-") || s[5..].parse::<u32>().is_ok())
        })
        .await
        .unwrap();
        assert_eq!(free.len(), "busy-".len() + 4, "{free}");
        let none = first_free_slug("full", 99, |_| async { Ok(true) }).await;
        assert!(matches!(
            none,
            Err(TenancyError::Naming(
                super::super::NamingError::SlugsTaken { .. }
            ))
        ));
    }

    #[test]
    fn a_template_renders_its_placeholders() {
        let t = DatabaseNameTemplate::parse("app_{random:12}_web").unwrap();
        let mut n = 0;
        let mut rand = |len: usize| {
            n += 1;
            "a".repeat(len)
        };
        assert_eq!(t.render_with("acme", &mut rand), "app_aaaaaaaaaaaa_web");
        assert!(t.is_random());
        let t = DatabaseNameTemplate::parse("t_{slug_underscored}").unwrap();
        assert_eq!(t.render("big-co"), "t_big_co");
        assert!(!t.is_random());
        assert_eq!(
            DatabaseNameTemplate::parse("{slug}").unwrap().render("x"),
            "x"
        );
        let real = DatabaseNameTemplate::parse("app_{random:12}_web").unwrap();
        let (a, b) = (real.render("acme"), real.render("acme"));
        assert_ne!(a, b);
        assert!(DatabaseName::new(a).is_ok());
    }

    #[test]
    fn a_bad_template_is_refused() {
        for bad in [
            "",
            "App_{slug}",
            "a_{nope}",
            "a_{random:0}",
            "a_{random:33}",
            "a_{random:x}",
            "a_{slug",
            "a b",
        ] {
            assert!(DatabaseNameTemplate::parse(bad).is_err(), "{bad:?}");
        }
        let e = DatabaseNameTemplate::parse("a_{random:33}").unwrap_err();
        assert_eq!(e.what, TemplateFault::RandomLength("random:33".into()));
        assert_eq!(
            DatabaseNameTemplate::parse("").unwrap_err().what,
            TemplateFault::Empty
        );
    }

    #[test]
    fn a_request_name_wins_over_the_rule() {
        let mut hooks = ProvisionHooks::default();
        hooks.set_database_name(NameRule::Template(
            DatabaseNameTemplate::parse("db_{slug_underscored}").unwrap(),
        ));
        let r = super::super::provision::ProvisionRequest::on_server("big-co", "main");
        assert_eq!(hooks.database_name_for(&r), ("db_big_co".to_owned(), false));
        let r = r.with_database_name(Some("chosen".into()));
        assert_eq!(hooks.database_name_for(&r), ("chosen".to_owned(), false));
        let plain = ProvisionHooks::default();
        reset_provision_settings();
        let r = super::super::provision::ProvisionRequest::on_server("big-co", "main");
        assert_eq!(plain.database_name_for(&r), ("big-co".to_owned(), false));
    }

    #[test]
    fn step_names_fit_the_event_column() {
        assert!(check_step_name("create_queue").is_ok());
        assert!(check_step_name(&"a".repeat(28)).is_ok());
        for bad in ["", "Create", "a-b", "a b", &"a".repeat(29)] {
            assert!(check_step_name(bad).is_err(), "{bad:?}");
        }
        assert!(format!("app:{}", "a".repeat(28)).len() <= 32);
    }

    #[test]
    fn a_name_without_a_rule_needs_only_be_legal() {
        assert!(check_database_name_with("app_0123456789ab_web", None).is_ok());
        assert!(check_database_name_with("Bad", None).is_err());
    }

    #[test]
    fn a_name_the_schema_alias_pattern_misses_is_refused() {
        use crate::sql::schema_alias::NoTenant;
        let rule = crate::sql::schema_alias::SchemaAliasRule::new(
            "(?P<prefix>app_[0-9a-f]{12})_web",
            NoTenant::Error,
            [("extra", "{prefix}_extra")],
        )
        .unwrap();
        assert!(check_database_name_with("app_0123456789ab_web", Some(&rule)).is_ok());
        let refused = check_database_name_with("acme", Some(&rule)).unwrap_err();
        assert!(refused.contains("does not match"), "{refused}");
        assert!(refused.contains("app_[0-9a-f]{12}"), "{refused}");
        // Legal first: a bad name is refused before the pattern.
        assert!(check_database_name_with("App_x", Some(&rule)).is_err());
    }
}
