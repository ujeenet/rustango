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
//!   A tenant's pools are tagged as its own where they are built; any other
//!   pool (the registry, one opened by hand) gets the no-tenant rule
//!   (`no_tenant`);
//! - a held tenant connection names its tenant too;
//! - a bare driver connection names nothing, so its queries use the
//!   task's tenant ([`with_schema_names`], set for tenant requests,
//!   `tenancy::with_tenant`, jobs and migrations); with none they are
//!   refused.
//!
//! [`tenant_schema`] gives raw SQL the same answer, and
//! [`tenant_schema_on`] asks the server which database a bare
//! connection is on.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(feature = "tenancy")]
use std::sync::RwLock;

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
    /// A sibling name that is not lowercase `[a-z][a-z0-9_]*`.
    #[error(
        "sibling `{name}` must be lowercase letters, digits and `_`, start with a letter and be \
         at most 63 bytes"
    )]
    #[non_exhaustive]
    BadSiblingName { name: String },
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
         `{now}`; restore the rule (see \"Changing the rule\", \
         docs/tenant-databases.md#changing-the-rule)"
    )]
    #[non_exhaustive]
    RuleChanged {
        logical: String,
        claimed: String,
        now: String,
    },
    /// A rule is installed already: one rule per process.
    #[error("[tenancy.schema_aliases] is installed already; a process has one rule")]
    AlreadyInstalled,
    /// A tenant's name leaves a capture empty, so two tenants could get one name.
    #[error(
        "database `{tenant}` leaves the capture `{{{capture}}}` of [tenancy.schema_aliases] \
         pattern empty"
    )]
    #[non_exhaustive]
    EmptyCapture { tenant: String, capture: String },
    /// Two models put one table name in two schemas.
    #[error(
        "table `{table}` is in {} for `{model}` but in {} for `{other}`; a table name \
         takes one schema",
        schema_label(schema.as_deref()),
        schema_label(other_schema.as_deref())
    )]
    #[non_exhaustive]
    TwoSchemas {
        table: String,
        model: String,
        schema: Option<String>,
        other: String,
        other_schema: Option<String>,
    },
    /// The strict resolver got a name that is neither a map key nor one of
    /// the tenant's own databases.
    #[error("`{name}` is neither a schema alias nor one of tenant `{tenant}`'s own databases")]
    #[non_exhaustive]
    NotOwn { name: String, tenant: String },
    /// A write to a model on a shared name: every tenant reads those rows.
    #[error(
        "schema `{logical}` is the shared `{physical}`, which every tenant reads: writes to it \
         are refused"
    )]
    #[non_exhaustive]
    SharedReadOnly { logical: String, physical: String },
}

fn schema_label(schema: Option<&str>) -> String {
    schema.map_or_else(|| "no schema".to_owned(), |s| format!("schema `{s}`"))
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
pub struct SchemaNames(
    Inner,
    /// A schema-mode tenant's own schema, for its runtime tables.
    #[cfg(feature = "_dynmodels")]
    Option<Arc<str>>,
);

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
    /// A bare connection with no tenant scope around it.
    #[cfg(feature = "tenancy")]
    Unscoped,
    /// The request reached a second tenant's scope.
    #[cfg(feature = "tenancy")]
    TwoTenants,
    /// The request's tenant pool was not looked up yet.
    #[cfg(feature = "tenancy")]
    Unresolved,
    /// An untagged pool on a tenant's schema or database.
    #[cfg(all(feature = "tenancy", any(feature = "postgres", feature = "mysql")))]
    Untagged,
    /// The rule rendered a bad name for this tenant.
    #[cfg(feature = "tenancy")]
    Rendered(SchemaAliasError),
    /// A tenant's migration run with no rule installed.
    NeedsRule,
}

/// Why a managed table in another database needs a rule: under tenancy,
/// every tenant would share one literal schema.
pub(crate) const NEEDS_RULE: &str = "a managed table in another database needs \
                                     [tenancy.schema_aliases]: configure it, or mark the model \
                                     `managed = false`";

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
            Self::Unscoped => SchemaAliasError::Unsupported {
                logical,
                reason: "a bare connection outside any tenant scope names no tenant: run the \
                         query on the tenant's pool or connection, or inside `with_schema_names`",
            },
            #[cfg(feature = "tenancy")]
            Self::TwoTenants => SchemaAliasError::Unsupported {
                logical,
                reason: "this request was scoped to two tenants, so a bare connection's tenant \
                         is unknown: run the query on the tenant's pool or connection",
            },
            #[cfg(feature = "tenancy")]
            Self::Unresolved => SchemaAliasError::Unsupported {
                logical,
                reason: "the request's tenant pool was not looked up yet: take the connection \
                         from the `Tenant` extractor, or run the query on the tenant's pool",
            },
            #[cfg(all(feature = "tenancy", any(feature = "postgres", feature = "mysql")))]
            Self::Untagged => SchemaAliasError::Unsupported {
                logical,
                reason: "this pool sits on a tenant's schema or database but was not opened \
                         by `TenantPools`, so its tenant is unknown: use the tenant's pool",
            },
            #[cfg(feature = "tenancy")]
            Self::Rendered(e) => e.clone(),
            Self::NeedsRule => SchemaAliasError::Unsupported {
                logical,
                reason: NEEDS_RULE,
            },
        }
    }
}

impl SchemaNames {
    fn of(inner: Inner) -> Self {
        Self(
            inner,
            #[cfg(feature = "_dynmodels")]
            None,
        )
    }

    /// With the schema `find` gives for the tenant's runtime tables.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn owning(mut self, find: impl FnOnce() -> Option<Arc<str>>) -> Self {
        if self.1.is_none() && marked() {
            self.1 = find();
        }
        self
    }

    /// Logical names used as they are: the behaviour with no rule.
    pub(crate) fn logical() -> Self {
        Self::of(Inner::Logical)
    }

    pub(crate) fn refused(why: Refusal) -> Self {
        Self::of(Inner::Refused(Arc::new(why)))
    }

    /// `true` for a tenant name the rule's pattern does not match.
    #[cfg(feature = "tenancy")]
    fn misses_pattern(&self) -> bool {
        matches!(&self.0, Inner::Refused(r) if matches!(**r, Refusal::NoMatch { .. }))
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
        Ok(Self::of(Inner::Mapped(Arc::new(Mapped {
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

    /// The map's physical name for `logical`, when these names are mapped.
    fn mapped_name(&self, logical: &str) -> Option<&str> {
        match &self.0 {
            Inner::Mapped(m) => m.names.get(logical).map(String::as_str),
            _ => None,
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

    /// `true` when a managed placed table cannot be made here: a tenant
    /// with no rule, or `no_tenant = "logical"` names under one.
    pub(crate) fn needs_rule(&self) -> bool {
        match &self.0 {
            Inner::Refused(r) => matches!(**r, Refusal::NeedsRule),
            Inner::Logical => schema_aliases_configured(),
            Inner::Mapped(_) => false,
        }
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
    if crate::core::is_plain_identifier(name) && name.len() <= crate::core::MAX_IDENT {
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

/// One map entry.
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone)]
enum Entry {
    /// A name per tenant: the template uses every capture of the pattern.
    PerTenant(Vec<Part>),
    /// One name for every tenant: a template with no capture.
    Shared(super::server::SiblingName),
}

/// The rule from `[tenancy.schema_aliases]`: a regex on the tenant's
/// whole database name and one template per logical name.
///
/// ```
/// use rustango::tenancy::{NoTenant, SchemaAliasRule};
///
/// let rule = SchemaAliasRule::new(
///     r"(?P<prefix>app_[0-9a-f]{12})_web",
///     NoTenant::Error,
///     [("data_warehouse", "{prefix}_dw")],
/// )
/// .unwrap();
/// rustango::tenancy::install_schema_aliases(rule).unwrap();
/// ```
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone)]
pub struct SchemaAliasRule {
    /// `pattern` anchored at both ends.
    pattern: regex::Regex,
    /// The pattern as written, for messages.
    source: String,
    no_tenant: NoTenant,
    map: BTreeMap<String, Entry>,
}

#[cfg(feature = "tenancy")]
impl SchemaAliasRule {
    /// Build and check a rule. The regex compiles and must match the
    /// whole name. A template with captures must use every named capture
    /// of the pattern, so two tenants never render one name; a template
    /// with none is one shared name. Logical names and template text are
    /// identifier characters. No shared name, and with
    /// `NoTenant::Logical` no logical name, may match the pattern: it
    /// would be some tenant's own database.
    ///
    /// # Errors
    /// The first problem found: [`SchemaAliasError::BadPattern`],
    /// [`SchemaAliasError::UnknownCapture`],
    /// [`SchemaAliasError::UnusedCapture`], [`SchemaAliasError::BadTemplate`],
    /// [`SchemaAliasError::InvalidName`] or [`SchemaAliasError::Collision`].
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
        let compile = |p: &str| {
            regex::Regex::new(p).map_err(|e| SchemaAliasError::BadPattern {
                reason: e.to_string(),
            })
        };
        // The pattern alone first, so an error points at the text as written.
        compile(pattern)?;
        let regex = compile(&format!("^(?:{pattern})$"))?;
        let captures: Vec<&str> = regex.capture_names().flatten().collect();
        let tenants_name = |name: String, what: &str| SchemaAliasError::Collision {
            name,
            with: format!(
                "the [tenancy.schema_aliases] pattern: {what} must not be a name the \
                 pattern matches, which a tenant's own database could have"
            ),
        };
        let mut out = BTreeMap::new();
        for (logical, template) in map {
            let (logical, template) = (logical.into(), template.into());
            check_identifier(&logical, "[tenancy.schema_aliases.map] key")?;
            if no_tenant == NoTenant::Logical && regex.is_match(&logical) {
                return Err(tenants_name(
                    logical,
                    "with no_tenant = \"logical\" a map key",
                ));
            }
            let parts = parse_template(&logical, &template)?;
            if parts.is_empty() {
                return Err(SchemaAliasError::BadTemplate {
                    logical,
                    template,
                    reason: "it is empty",
                });
            }
            // `{a}{b}` renders `xy_z` for both `x`,`y_z` and `xy`,`_z`.
            if parts
                .windows(2)
                .any(|w| matches!(w, [Part::Capture(_), Part::Capture(_)]))
            {
                return Err(SchemaAliasError::BadTemplate {
                    logical,
                    template,
                    reason: "two captures next to each other: put text between them",
                });
            }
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
            let entry = if parts.iter().any(|p| matches!(p, Part::Capture(_))) {
                let used = |c: &&str| {
                    parts
                        .iter()
                        .any(|p| matches!(p, Part::Capture(u) if u == c))
                };
                if let Some(c) = captures.iter().find(|c| !used(c)) {
                    return Err(SchemaAliasError::UnusedCapture {
                        logical,
                        capture: (*c).to_owned(),
                    });
                }
                Entry::PerTenant(parts)
            } else {
                // Granted to and read by every tenant: never a reserved name.
                let shared = super::server::SiblingName::new(&template)?;
                if regex.is_match(&template) {
                    return Err(tenants_name(template, "a shared name"));
                }
                Entry::Shared(shared)
            };
            out.insert(logical, entry);
        }
        Ok(Self {
            pattern: regex,
            source: pattern.to_owned(),
            no_tenant,
            map: out,
        })
    }

    /// The names for a tenant whose database (Postgres schema mode: its
    /// schema) is `tenant`.
    #[cfg(test)]
    pub(crate) fn resolve(&self, tenant: &str) -> SchemaNames {
        self.render(tenant).unwrap_or_else(|| match self.no_tenant {
            NoTenant::Logical => SchemaNames::logical(),
            NoTenant::Error => self.no_match(tenant),
        })
    }

    /// [`Self::resolve`] for a known tenant: a name the pattern misses is
    /// refused whatever `no_tenant` says.
    pub(crate) fn resolve_tenant(&self, tenant: &str) -> SchemaNames {
        self.render(tenant).unwrap_or_else(|| self.no_match(tenant))
    }

    fn no_match(&self, tenant: &str) -> SchemaNames {
        SchemaNames::refused(Refusal::NoMatch {
            tenant: tenant.to_owned(),
            pattern: self.source.clone(),
        })
    }

    /// `tenant`'s names, or `None` when the pattern misses it.
    fn render(&self, tenant: &str) -> Option<SchemaNames> {
        let caps = self.pattern.captures(tenant)?;
        let mut names = BTreeMap::new();
        for (logical, entry) in &self.map {
            let parts = match entry {
                Entry::Shared(name) => {
                    names.insert(logical.clone(), name.as_str().to_owned());
                    continue;
                }
                Entry::PerTenant(parts) => parts,
            };
            let mut physical = String::new();
            for p in parts {
                match p {
                    Part::Text(t) => physical.push_str(t),
                    Part::Capture(c) => match caps.name(c).map(|m| m.as_str()) {
                        Some(v) if !v.is_empty() => physical.push_str(v),
                        // An empty capture drops the part that tells tenants apart.
                        _ => {
                            return Some(SchemaNames::refused(Refusal::Rendered(
                                SchemaAliasError::EmptyCapture {
                                    tenant: tenant.to_owned(),
                                    capture: c.clone(),
                                },
                            )))
                        }
                    },
                }
            }
            let checked = check_identifier(&physical, "physical name").and_then(|()| {
                // A sibling, unless it is the tenant's own name: never reserved,
                // and never a name another tenant's own database could have.
                if physical == tenant {
                    Ok(())
                } else if self.pattern.is_match(&physical) {
                    Err(SchemaAliasError::Collision {
                        name: physical.clone(),
                        with: "the [tenancy.schema_aliases] pattern: another tenant's own \
                               database could have that name"
                            .to_owned(),
                    })
                } else {
                    super::server::refuse_reserved(&physical)
                }
            });
            if let Err(e) = checked {
                return Some(SchemaNames::refused(Refusal::Rendered(e)));
            }
            names.insert(logical.clone(), physical);
        }
        Some(SchemaNames::of(Inner::Mapped(Arc::new(Mapped {
            tenant: tenant.to_owned(),
            names,
        }))))
    }

    /// The per-tenant names the templates give `tenant`, other than its own,
    /// before any check: what another tenant's own name must not be.
    pub(crate) fn rendered_siblings(&self, tenant: &str) -> Vec<String> {
        let Some(caps) = self.pattern.captures(tenant) else {
            return Vec::new();
        };
        let mut out: Vec<String> = self
            .map
            .values()
            .filter_map(|e| match e {
                Entry::PerTenant(parts) => Some(parts),
                Entry::Shared(_) => None,
            })
            .map(|parts| {
                parts
                    .iter()
                    .map(|p| match p {
                        Part::Text(t) => t.as_str(),
                        Part::Capture(c) => caps.name(c).map_or("", |m| m.as_str()),
                    })
                    .collect::<String>()
            })
            .filter(|p| p != tenant)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The names with no tenant (the registry, the apex, a CLI verb):
    /// `no_tenant` decides.
    pub(crate) fn no_tenant(&self) -> SchemaNames {
        match self.no_tenant {
            NoTenant::Logical => SchemaNames::logical(),
            NoTenant::Error => SchemaNames::refused(Refusal::NoTenant),
        }
    }

    /// `true` when the map has `logical`.
    pub(crate) fn maps(&self, logical: &str) -> bool {
        self.map.contains_key(logical)
    }

    /// `true` when `logical` is one shared name for every tenant.
    pub(crate) fn is_shared(&self, logical: &str) -> bool {
        matches!(self.map.get(logical), Some(Entry::Shared(_)))
    }

    /// The logical names each tenant gets a name of its own for.
    pub(crate) fn per_tenant(&self) -> impl Iterator<Item = &str> {
        self.map
            .iter()
            .filter(|(_, e)| matches!(e, Entry::PerTenant(_)))
            .map(|(l, _)| l.as_str())
    }

    /// The physical names every tenant shares.
    pub(crate) fn shared(&self) -> impl Iterator<Item = &super::server::SiblingName> {
        self.map.values().filter_map(|e| match e {
            Entry::Shared(name) => Some(name),
            Entry::PerTenant(_) => None,
        })
    }

    /// Names that are no one tenant's: every shared name, and with
    /// `no_tenant = "logical"` every logical name, which the registry uses.
    pub(crate) fn not_per_tenant(&self) -> impl Iterator<Item = &str> {
        let logical = (self.no_tenant == NoTenant::Logical).then_some(self.map.keys());
        self.shared()
            .map(super::server::SiblingName::as_str)
            .chain(logical.into_iter().flatten().map(String::as_str))
    }

    /// `true` when `name` matches the pattern.
    pub(crate) fn matches(&self, name: &str) -> bool {
        self.pattern.is_match(name)
    }

    /// The pattern as written.
    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    /// The named captures of `name`, or `None` when the pattern misses it.
    pub(crate) fn captures(&self, name: &str) -> Option<BTreeMap<String, String>> {
        let caps = self.pattern.captures(name)?;
        Some(
            self.pattern
                .capture_names()
                .flatten()
                .filter_map(|n| Some((n.to_owned(), caps.name(n)?.as_str().to_owned())))
                .collect(),
        )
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
            if name.is_empty() || !name.bytes().all(crate::core::is_ident_byte) {
                return Err(bad("a placeholder must be `{capture_name}`"));
            }
            parts.push(Part::Capture(name.to_owned()));
            rest = &after[end + 1..];
        } else {
            let end = rest.find('{').unwrap_or(rest.len());
            let text = &rest[..end];
            if !text.bytes().all(crate::core::is_ident_byte) {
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

pub(crate) const SQLITE_UNSUPPORTED: &str =
    "schema aliases need MySQL (sibling databases) or Postgres (schemas); SQLite is not supported";

#[cfg(feature = "tenancy")]
fn installed() -> &'static RwLock<Option<Arc<SchemaAliasRule>>> {
    static RULE: std::sync::OnceLock<RwLock<Option<Arc<SchemaAliasRule>>>> =
        std::sync::OnceLock::new();
    RULE.get_or_init(Default::default)
}

/// Install the process-wide rule. Set once: a process has one rule, so
/// a cached name never goes stale. `Cli::with_settings` calls it from
/// `[tenancy.schema_aliases]`; call it yourself before the first query
/// when you build the rule in code.
///
/// # Errors
/// Nothing is installed on an error:
/// [`SchemaAliasError::AlreadyInstalled`] on a second call,
/// [`SchemaAliasError::TwoSchemas`] for two models that give one table
/// two schemas, [`SchemaAliasError::MissingModels`] for a model's logical
/// name that the rule's map lacks.
#[cfg(feature = "tenancy")]
pub fn install_schema_aliases(rule: SchemaAliasRule) -> Result<(), SchemaAliasError> {
    let mut slot = installed()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_some() {
        return Err(SchemaAliasError::AlreadyInstalled);
    }
    check_table_schemas()?;
    rule.check_models()?;
    *slot = Some(Arc::new(rule));
    CONFIGURED.store(true, Ordering::Release);
    Ok(())
}

/// Remove the rule and its cached names, so a test can install another.
#[cfg(all(feature = "tenancy", any(test, feature = "testkit")))]
pub(crate) fn uninstall_for_tests() {
    let mut slot = installed()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    CONFIGURED.store(false, Ordering::Release);
    *slot = None;
    cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// One table name, one schema, over every registered model: the engines'
/// state, `ModelEntry::for_table` and the admin key tables by bare name.
///
/// # Errors
/// [`SchemaAliasError::TwoSchemas`] naming the first such table.
pub(crate) fn check_table_schemas() -> Result<(), SchemaAliasError> {
    one_schema_per_table(
        crate::core::inventory::iter::<crate::core::ModelEntry>
            .into_iter()
            .map(|e| e.schema),
    )
}

fn one_schema_per_table<'a>(
    models: impl IntoIterator<Item = &'a crate::core::ModelSchema>,
) -> Result<(), SchemaAliasError> {
    let mut models: Vec<_> = models.into_iter().collect();
    // Sorted, so the error names the same pair on every build.
    models.sort_by_key(|m| (m.table, m.name));
    match models
        .windows(2)
        .find(|w| w[0].table == w[1].table && w[0].table_schema != w[1].table_schema)
    {
        None => Ok(()),
        Some(w) => Err(SchemaAliasError::TwoSchemas {
            table: w[0].table.to_owned(),
            model: w[0].name.to_owned(),
            schema: w[0].table_schema.map(str::to_owned),
            other: w[1].name.to_owned(),
            other_schema: w[1].table_schema.map(str::to_owned),
        }),
    }
}

/// Refuse a write to a model on `logical` when the installed rule makes it
/// a shared name: read-only to every tenant whatever the login may do.
///
/// # Errors
/// [`SchemaAliasError::SharedReadOnly`].
pub(crate) fn refuse_shared_write(logical: &str) -> Result<(), SchemaAliasError> {
    #[cfg(feature = "tenancy")]
    if let Some(rule) = schema_alias_rule() {
        if let Some(Entry::Shared(name)) = rule.map.get(logical) {
            return Err(SchemaAliasError::SharedReadOnly {
                logical: logical.to_owned(),
                physical: name.as_str().to_owned(),
            });
        }
    }
    let _ = logical;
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
#[cfg(feature = "tenancy")]
const CACHE_CAP: usize = 10_000;

#[cfg(feature = "tenancy")]
type Cache = RwLock<std::collections::HashMap<String, SchemaNames>>;

#[cfg(feature = "tenancy")]
fn cache() -> &'static Cache {
    static CACHE: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The database (Postgres schema mode: the schema) `pool` runs in, as the
/// rule sees it. `None` on SQLite.
#[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
pub(crate) fn pool_target_name(pool: &Pool) -> Option<String> {
    let tagged = tagged_tenant(pool);
    if tagged.is_some() {
        return tagged;
    }
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => p.connect_options().get_database().map(str::to_owned),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => p.connect_options().get_database().map(str::to_owned),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => None,
    }
}

/// [`for_pool`] for a pool tagged as a tenant's or the registry's, else
/// `None`: deferred work on it then uses these names, not its caller's.
#[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
pub(crate) fn tagged_names(pool: &Pool) -> Option<SchemaNames> {
    if !schema_aliases_configured() || !pool.with_role(|r| r.is_some()) {
        return None;
    }
    Some(for_pool(pool))
}

/// The schema or database `pool` was tagged with as a tenant's.
pub(crate) fn tagged_tenant(pool: &Pool) -> Option<String> {
    pool.with_role(|r| match r {
        Some(super::PoolRole::Tenant(place)) => Some(place.name().to_owned()),
        _ => None,
    })
}

/// The names queries through `pool` use: a tenant's pool resolves from its
/// schema or database, cached per name; the registry gets `no_tenant`, and
/// so does an untagged pool unless it sits on a tenant's place.
pub(crate) fn for_pool(pool: &Pool) -> SchemaNames {
    let names = aliases_of(pool);
    #[cfg(feature = "_dynmodels")]
    let names = names.owning(|| super::tenant_schema_of(pool).map(Arc::from));
    names
}

fn aliases_of(pool: &Pool) -> SchemaNames {
    if !schema_aliases_configured() {
        return SchemaNames::logical();
    }
    if pool.dialect().kind() == super::DialectKind::Sqlite {
        return SchemaNames::refused(Refusal::Unsupported(SQLITE_UNSUPPORTED));
    }
    pool.with_role(|role| match role {
        Some(super::PoolRole::Tenant(place)) => names_for_tenant(place.name()),
        Some(super::PoolRole::Registry) => no_tenant_names(),
        None => untagged_names(pool),
    })
}

/// An untagged pool on a schema or database the rule matches is a tenant's
/// pool that lost its tag (new connect options): refused, not `no_tenant`.
fn untagged_names(pool: &Pool) -> SchemaNames {
    #[cfg(all(feature = "tenancy", any(feature = "postgres", feature = "mysql")))]
    {
        let on_tenant = |name: &str| !names_for_tenant(name).misses_pattern();
        let tenant = match pool {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => {
                let o = p.connect_options();
                let schema = o.get_options().and_then(options_search_path);
                schema.as_deref().is_some_and(on_tenant) || o.get_database().is_some_and(on_tenant)
            }
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => p.connect_options().get_database().is_some_and(on_tenant),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(_) => false,
        };
        if tenant {
            return SchemaNames::refused(Refusal::Untagged);
        }
    }
    let _ = pool;
    no_tenant_names()
}

/// The first `search_path` schema a PG startup-options string sets.
#[cfg(all(feature = "postgres", feature = "tenancy"))]
fn options_search_path(options: &str) -> Option<String> {
    let at = options.find("search_path=")? + "search_path=".len();
    let mut value = String::new();
    let mut chars = options[at..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => value.push(chars.next()?),
            ' ' => break,
            c => value.push(c),
        }
    }
    first_path_entry(&value, "")
}

/// The names of the tenant whose schema or database is `name`, cached by
/// name. A tenant the pattern does not match is refused, whatever
/// `no_tenant` says. A hit is one read lock: no regex, no allocation. With
/// no rule: logical, and nothing is cached, so every entry comes from the
/// one rule a process has.
pub(crate) fn names_for_tenant(name: &str) -> SchemaNames {
    #[cfg(feature = "tenancy")]
    if schema_aliases_configured() {
        if let Some(hit) = cache()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
        {
            return hit.clone();
        }
        if let Some(rule) = schema_alias_rule() {
            let names = rule.resolve_tenant(name);
            let mut cache = cache()
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            insert_capped(&mut cache, CACHE_CAP, name, &names);
            return names;
        }
    }
    let _ = name;
    SchemaNames::logical()
}

/// Cache `names` under `name`. At `cap` one entry goes, not all: a full
/// clear made every tenant refill at once under the write lock.
#[cfg(feature = "tenancy")]
fn insert_capped(
    cache: &mut std::collections::HashMap<String, SchemaNames>,
    cap: usize,
    name: &str,
    names: &SchemaNames,
) {
    // The cap only bounds a fleet of databases that come and go.
    if cache.len() >= cap && !cache.contains_key(name) {
        // Hash order: an arbitrary entry, not the oldest.
        if let Some(gone) = cache.keys().next().cloned() {
            cache.remove(&gone);
        }
    }
    cache.insert(name.to_owned(), names.clone());
}

/// [`names_for_tenant`] for a name not known to be a tenant's: a miss of
/// the pattern follows `no_tenant` instead of being refused.
#[cfg(feature = "tenancy")]
pub(crate) fn names_cached(name: &str) -> SchemaNames {
    let names = names_for_tenant(name);
    if names.misses_pattern()
        && schema_alias_rule().is_some_and(|r| r.no_tenant == NoTenant::Logical)
    {
        return SchemaNames::logical();
    }
    names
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

/// What a registry's bare connection reports as its place: MySQL its
/// database, Postgres its first `search_path` schema (`public` by default).
#[cfg(feature = "tenancy")]
fn registry_places() -> &'static RwLock<std::collections::HashSet<String>> {
    static PLACES: std::sync::OnceLock<RwLock<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    PLACES.get_or_init(Default::default)
}

/// Remember `registry`'s place, so its bare connections get `no_tenant`.
#[cfg(feature = "tenancy")]
pub(crate) fn note_registry(registry: &Pool) {
    let place = match registry {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => Some(
            p.connect_options()
                .get_options()
                .and_then(options_search_path)
                .unwrap_or_else(|| "public".to_owned()),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => p.connect_options().get_database().map(str::to_owned),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => None,
    };
    let Some(place) = place else {
        return;
    };
    registry_places()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(place);
}

/// The names a bare connection on `place` uses: `no_tenant` on a
/// registry's place, else the tenant's.
fn names_for_place(place: &str) -> SchemaNames {
    #[cfg(feature = "tenancy")]
    if registry_places()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(place)
    {
        return no_tenant_names();
    }
    names_for_tenant(place)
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

/// What a request's bare connections name, seeded by the dispatcher.
#[cfg(feature = "tenancy")]
#[derive(Clone)]
pub(crate) enum Seed {
    /// No tenant was dispatched: the `no_tenant` names.
    NoTenant,
    /// The dispatched tenant, through the request's one pool for it,
    /// filled on first lookup.
    Tenant(Arc<tokio::sync::OnceCell<Pool>>),
    /// The dispatched schema-mode tenant: its schema, known with no pool.
    Schema(String),
    /// Scoped to two tenants: refused.
    Refused,
}

#[cfg(feature = "tenancy")]
impl Seed {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::NoTenant, Self::NoTenant) => true,
            (Self::Tenant(a), Self::Tenant(b)) => Arc::ptr_eq(a, b),
            (Self::Schema(a), Self::Schema(b)) => a == b,
            _ => false,
        }
    }

    fn names(&self) -> SchemaNames {
        match self {
            Self::NoTenant => no_tenant_names(),
            Self::Tenant(pool) => pool
                .get()
                .map_or_else(|| SchemaNames::refused(Refusal::Unresolved), for_pool),
            Self::Schema(schema) => names_for_tenant(schema),
            Self::Refused => SchemaNames::refused(Refusal::TwoTenants),
        }
    }
}

#[cfg(feature = "tenancy")]
tokio::task_local! {
    /// One request's tenant, seeded once by the dispatcher; pool accessors
    /// never write it.
    static REQUEST: Arc<RwLock<Seed>>;
}

/// Run `fut` (one request) with `seed` as its tenant. A nested scope
/// shares the outer one; a different seed turns it into [`Seed::Refused`].
#[cfg(feature = "tenancy")]
pub(crate) async fn request_scope<F, T>(seed: Seed, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let joined = REQUEST.try_with(|slot| {
        let mut slot = slot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !slot.same(&seed) {
            *slot = Seed::Refused;
        }
    });
    if joined.is_ok() {
        return fut.await;
    }
    REQUEST.scope(Arc::new(RwLock::new(seed)), fut).await
}

/// The names the request's seed gives, inside a request.
fn request_names() -> Option<SchemaNames> {
    #[cfg(feature = "tenancy")]
    {
        REQUEST
            .try_with(|slot| {
                slot.read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .names()
            })
            .ok()
    }
    #[cfg(not(feature = "tenancy"))]
    None
}

/// `ModelSchema::table_schema` of a runtime model read from a schema-mode
/// tenant: the writer qualifies it with the running task's tenant schema.
#[cfg(feature = "_dynmodels")]
pub(crate) const TENANT_SCHEMA_MARK: &str = "\u{1}tenant";

/// Set with the first model that has the mark: a process without one looks up
/// no tenant schema.
#[cfg(feature = "_dynmodels")]
static MARKED: AtomicBool = AtomicBool::new(false);

/// [`TENANT_SCHEMA_MARK`], from now on resolved for every executor that knows
/// its tenant.
#[cfg(feature = "_dynmodels")]
pub(crate) fn mark() -> &'static str {
    MARKED.store(true, Ordering::Release);
    TENANT_SCHEMA_MARK
}

#[cfg(feature = "_dynmodels")]
fn marked() -> bool {
    MARKED.load(Ordering::Acquire)
}

/// Whether a statement's names depend on the pool it runs on.
pub(crate) fn names_matter() -> bool {
    #[cfg(feature = "_dynmodels")]
    if marked() {
        return true;
    }
    schema_aliases_configured()
}

#[cfg(feature = "_dynmodels")]
tokio::task_local! {
    /// The tenant schema a runtime model's statements run in.
    static TENANT_SCHEMA: std::sync::Arc<str>;
}

/// Run `fut` with `schema` for every [`TENANT_SCHEMA_MARK`] table it writes.
#[cfg(feature = "_dynmodels")]
pub(crate) async fn in_tenant_schema<F: std::future::Future>(
    schema: Option<std::sync::Arc<str>>,
    fut: F,
) -> F::Output {
    match schema {
        Some(s) => TENANT_SCHEMA.scope(s, fut).await,
        None => fut.await,
    }
}

/// The schema of the runtime tables of the statement written now: its
/// executor's, else the one [`in_tenant_schema`] set for this task.
#[cfg(feature = "_dynmodels")]
pub(crate) fn running_tenant_schema() -> Option<std::sync::Arc<str>> {
    let own = RENDER.with(|r| r.borrow().as_ref().and_then(|n| n.1.clone()));
    own.or_else(|| TENANT_SCHEMA.try_with(Clone::clone).ok())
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
/// use rustango::core::Model as _;
/// use rustango::sql::{compile_with_names, Auto, Dialect as _, Postgres, SchemaNames};
///
/// #[derive(rustango::Model, Debug, Clone)]
/// #[rustango(table = "facts", schema = "dw")]
/// pub struct Fact {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
/// }
///
/// # fn main() {
/// let names = SchemaNames::mapped("t1_web", [("dw", "t1_dw")]).unwrap();
/// let q = Fact::objects().compile().unwrap();
/// let sql = compile_with_names(names, || Postgres.compile_select(&q)).unwrap().sql;
/// assert!(sql.contains(r#""t1_dw"."facts""#), "{sql}");
/// # }
/// ```
pub fn compile_with_names<R>(names: SchemaNames, f: impl FnOnce() -> R) -> R {
    render_in(Some(names), f)
}

/// Compile with `pool`'s names.
pub(crate) fn render_on<R>(pool: &Pool, f: impl FnOnce() -> R) -> R {
    if !names_matter() {
        return f();
    }
    render_in(Some(for_pool(pool)), f)
}

/// The names a statement written now uses: the compile's own, else the
/// task's tenant. With neither, nothing names the tenant: refused.
pub(crate) fn current_names() -> SchemaNames {
    if let Some(n) = RENDER.with(|r| r.borrow().clone()) {
        return n;
    }
    if !schema_aliases_configured() {
        return SchemaNames::logical();
    }
    ambient_names().unwrap_or_else(unscoped)
}

/// What a statement with no tenant scope gets.
fn unscoped() -> SchemaNames {
    #[cfg(feature = "tenancy")]
    {
        SchemaNames::refused(Refusal::Unscoped)
    }
    #[cfg(not(feature = "tenancy"))]
    no_tenant_names()
}

/// The task's tenant names, if a scope set them.
pub(crate) fn ambient_names() -> Option<SchemaNames> {
    AMBIENT.try_with(Clone::clone).ok().or_else(request_names)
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

    /// The tenant's own database (Postgres schema mode: its schema), when
    /// this source is a tenant's: the rule's match, else its pool's tag.
    fn own_name(&self) -> Option<String>;

    /// Its backend, when it knows one.
    #[doc(hidden)]
    fn dialect_kind(&self) -> Option<super::DialectKind>;
}

impl sealed::Sealed for SchemaNames {}
impl SchemaSource for SchemaNames {
    fn schema_names(&self) -> SchemaNames {
        self.clone()
    }
    fn own_name(&self) -> Option<String> {
        self.tenant().map(str::to_owned)
    }
    fn dialect_kind(&self) -> Option<super::DialectKind> {
        None
    }
}

impl sealed::Sealed for Pool {}
impl SchemaSource for Pool {
    fn schema_names(&self) -> SchemaNames {
        for_pool(self)
    }
    fn own_name(&self) -> Option<String> {
        tagged_tenant(self)
    }
    fn dialect_kind(&self) -> Option<super::DialectKind> {
        Some(self.dialect().kind())
    }
}

impl sealed::Sealed for super::PoolTx<'_> {}
impl SchemaSource for super::PoolTx<'_> {
    fn schema_names(&self) -> SchemaNames {
        self.schema_names()
    }
    fn own_name(&self) -> Option<String> {
        self.own_name()
    }
    fn dialect_kind(&self) -> Option<super::DialectKind> {
        Some(self.dialect().kind())
    }
}

impl sealed::Sealed for super::PoolConn {}
impl SchemaSource for super::PoolConn {
    fn schema_names(&self) -> SchemaNames {
        self.schema_names()
    }
    fn own_name(&self) -> Option<String> {
        self.own_name()
    }
    fn dialect_kind(&self) -> Option<super::DialectKind> {
        Some(self.dialect().kind())
    }
}

impl<C: super::TempHost> sealed::Sealed for super::TempConn<C> {}
impl<C: super::TempHost> SchemaSource for super::TempConn<C> {
    fn schema_names(&self) -> SchemaNames {
        self.conn_ref().schema_names()
    }
    fn own_name(&self) -> Option<String> {
        self.conn_ref().own_name()
    }
    fn dialect_kind(&self) -> Option<super::DialectKind> {
        Some(self.conn_ref().dialect().kind())
    }
}

macro_rules! sqlx_pool_source {
    ($feature:literal, $db:ty) => {
        #[cfg(feature = $feature)]
        impl sealed::Sealed for crate::sql::DbPool<$db> {}
        #[cfg(feature = $feature)]
        impl SchemaSource for crate::sql::DbPool<$db> {
            fn schema_names(&self) -> SchemaNames {
                for_pool(&Pool::from(self.clone()))
            }
            fn own_name(&self) -> Option<String> {
                tagged_tenant(&Pool::from(self.clone()))
            }
            fn dialect_kind(&self) -> Option<super::DialectKind> {
                Some(Pool::from(self.clone()).dialect().kind())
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
    fn own_name(&self) -> Option<String> {
        current_names().tenant().map(str::to_owned)
    }
    fn dialect_kind(&self) -> Option<super::DialectKind> {
        None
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

/// [`tenant_schema`] for any connection. One that names its tenant (a
/// pool, a held tenant connection, a transaction) answers from that; a bare
/// driver connection asks the server which database it is on (Postgres:
/// its schema when the rule matches it, else its database).
///
/// # Errors
/// The query failing, [`SchemaAliasError::Unsupported`] on SQLite, on a
/// connection on no database, or on Postgres when the first `search_path`
/// entry is not the schema in use (it does not exist), or as
/// [`SchemaNames::physical`].
pub async fn tenant_schema_on<'c, E>(logical: &str, conn: E) -> Result<String, super::ExecError>
where
    E: super::SqlExecutor<'c>,
{
    if !schema_aliases_configured() {
        return Ok(logical.to_owned());
    }
    let at = located_on(logical, conn).await?;
    Ok(at.names.physical(logical)?.to_owned())
}

/// The physical name for `name`, a schema or database name read from data:
/// a map key gives its physical name, one of the tenant's own databases
/// ([`tenant_databases`]) is itself, anything else is refused, whatever
/// `no_tenant` says.
///
/// ```
/// use rustango::sql::{tenant_schema_strict, SchemaAliasError, SchemaNames};
/// let names = SchemaNames::mapped("t1_web", [("dw", "t1_dw")])?;
/// assert_eq!(tenant_schema_strict("dw", &names)?, "t1_dw");
/// assert_eq!(tenant_schema_strict("t1_web", &names)?, "t1_web");
/// let err = tenant_schema_strict("t2_dw", &names).unwrap_err();
/// assert!(matches!(err, SchemaAliasError::NotOwn { .. }));
/// # Ok::<(), SchemaAliasError>(())
/// ```
///
/// # Errors
/// [`SchemaAliasError::InvalidName`] for a name that is no identifier,
/// [`SchemaAliasError::NotOwn`] for another tenant's or a shared name,
/// [`SchemaAliasError::Unsupported`] on SQLite or for a source that names
/// no tenant, or as [`SchemaNames::physical`] when the names are refused.
pub fn tenant_schema_strict<S: SchemaSource + ?Sized>(
    name: &str,
    source: &S,
) -> Result<String, SchemaAliasError> {
    Located::of(source).strict(name)
}

/// The tenant's own databases (Postgres schema mode: schemas), its own
/// first, then its per-tenant siblings; never a shared one. For checking
/// a name before it is saved.
///
/// # Errors
/// As [`tenant_schema_strict`]; an error's logical name is `*`.
pub fn tenant_databases<S: SchemaSource + ?Sized>(
    source: &S,
) -> Result<Vec<String>, SchemaAliasError> {
    Located::of(source).own(ANY_SCHEMA).map(Own::into_vec)
}

/// [`tenant_schema_strict`] for any connection, read as
/// [`tenant_schema_on`] reads it. With no rule a bare driver connection
/// names no tenant, so it is refused.
///
/// # Errors
/// The query failing, or as [`tenant_schema_strict`].
pub async fn tenant_schema_strict_on<'c, E>(name: &str, conn: E) -> Result<String, super::ExecError>
where
    E: super::SqlExecutor<'c>,
{
    check_identifier(name, STRICT_NAME)?;
    Ok(located_on(name, conn).await?.strict(name)?)
}

/// [`tenant_databases`] for any connection, read as [`tenant_schema_on`]
/// reads it.
///
/// # Errors
/// The query failing, or as [`tenant_databases`].
pub async fn tenant_databases_on<'c, E>(conn: E) -> Result<Vec<String>, super::ExecError>
where
    E: super::SqlExecutor<'c>,
{
    let at = located_on(ANY_SCHEMA, conn).await?;
    Ok(at.own(ANY_SCHEMA).map(Own::into_vec)?)
}

/// The logical name [`tenant_databases`] errors carry: it resolves no one name.
const ANY_SCHEMA: &str = "*";

const STRICT_NAME: &str = "schema name";

const NAMES_NO_TENANT: &str = "the strict resolver needs a tenant and this source names none: \
                               pass the tenant's pool, connection or `Tenant` extractor";

/// What a strict lookup reads: the source's names, its own name, its backend.
struct Located {
    names: SchemaNames,
    own: Option<String>,
    kind: Option<super::DialectKind>,
}

/// A tenant's own databases.
struct Own {
    tenant: String,
    siblings: Vec<String>,
}

impl Own {
    fn into_vec(self) -> Vec<String> {
        std::iter::once(self.tenant).chain(self.siblings).collect()
    }
}

impl Located {
    fn of<S: SchemaSource + ?Sized>(source: &S) -> Self {
        Self {
            names: source.schema_names(),
            own: source.own_name(),
            kind: source.dialect_kind(),
        }
    }

    /// The tenant's own databases; `name` labels the errors.
    fn own(&self, name: &str) -> Result<Own, SchemaAliasError> {
        let unsupported = |reason| SchemaAliasError::Unsupported {
            logical: name.to_owned(),
            reason,
        };
        if self.kind == Some(super::DialectKind::Sqlite) {
            return Err(unsupported(SQLITE_UNSUPPORTED));
        }
        match &self.names.0 {
            Inner::Refused(why) => Err(why.error(name)),
            Inner::Mapped(m) => {
                let mut siblings: Vec<String> = m
                    .names
                    .iter()
                    .filter(|(logical, physical)| **physical != m.tenant && !is_shared(logical))
                    .map(|(_, physical)| physical.clone())
                    .collect();
                siblings.sort_unstable();
                siblings.dedup();
                Ok(Own {
                    tenant: m.tenant.clone(),
                    siblings,
                })
            }
            // Under a rule only its match names a tenant.
            Inner::Logical if schema_aliases_configured() => Err(unsupported(NAMES_NO_TENANT)),
            Inner::Logical => match &self.own {
                Some(own) => Ok(Own {
                    tenant: own.clone(),
                    siblings: Vec::new(),
                }),
                None => Err(unsupported(NAMES_NO_TENANT)),
            },
        }
    }

    /// A map key's physical name, or `name` when it is the tenant's own.
    fn strict(&self, name: &str) -> Result<String, SchemaAliasError> {
        check_identifier(name, STRICT_NAME)?;
        let own = self.own(name)?;
        if let Some(physical) = self.names.mapped_name(name) {
            return Ok(physical.to_owned());
        }
        if own.tenant == name || own.siblings.iter().any(|s| s == name) {
            return Ok(name.to_owned());
        }
        Err(SchemaAliasError::NotOwn {
            name: name.to_owned(),
            tenant: own.tenant,
        })
    }
}

/// `true` when the installed rule gives `logical` one name for every tenant.
fn is_shared(logical: &str) -> bool {
    #[cfg(feature = "tenancy")]
    if let Some(rule) = schema_alias_rule() {
        return rule.is_shared(logical);
    }
    let _ = logical;
    false
}

/// What `conn`'s queries resolve from. One that names its tenant answers
/// from that; a bare driver connection asks the server which database it
/// is on, and with no rule names no tenant. `logical` labels the errors.
async fn located_on<'c, E>(logical: &str, conn: E) -> Result<Located, super::ExecError>
where
    E: super::SqlExecutor<'c>,
{
    let kind = Some(conn.dialect().kind());
    if let Some(names) = conn.schema_names() {
        let own = conn.own_name();
        return Ok(Located { names, own, kind });
    }
    let bare = |names| Located {
        names,
        own: None,
        kind,
    };
    if !schema_aliases_configured() {
        return Ok(bare(SchemaNames::logical()));
    }
    let unsupported = |reason| SchemaAliasError::Unsupported {
        logical: logical.to_owned(),
        reason,
    };
    let sql = match conn.dialect().kind() {
        super::DialectKind::Postgres => {
            "SELECT (current_schemas(false))[1]::text, current_setting('search_path'), \
             current_user::text, current_database()::text"
        }
        super::DialectKind::Mysql => "SELECT DATABASE()",
        super::DialectKind::Sqlite => return Err(unsupported(SQLITE_UNSUPPORTED).into()),
    };
    let rows = super::executor::run_on(
        conn,
        sql,
        super::BindParams::default(),
        super::executor::opt_strings,
    )
    .await?;
    let [name, path, user, database] = rows.into_iter().next().unwrap_or_default();
    let name = name.ok_or_else(|| unsupported("the connection is on no database"))?;
    if let Some(path) = path {
        if !path_leads_with(&path, user.as_deref().unwrap_or_default(), &name) {
            return Err(unsupported(
                "the connection's first search_path schema does not exist, so queries fall \
                 through to the next one",
            )
            .into());
        }
    }
    #[cfg(feature = "tenancy")]
    if let Some(names) = database
        .as_deref()
        .and_then(|db| database_tenant_names(&name, db))
    {
        return Ok(bare(names));
    }
    let _ = database;
    Ok(bare(names_for_place(&name)))
}

/// Postgres, as [`pool_target_name`] reads a pool: a schema the rule
/// matches is a schema tenant's; else a database it matches is a database
/// tenant's, whose schema is `public`.
#[cfg(feature = "tenancy")]
fn database_tenant_names(schema: &str, database: &str) -> Option<SchemaNames> {
    if !names_for_tenant(schema).misses_pattern() {
        return None;
    }
    let names = names_for_tenant(database);
    (!names.misses_pattern()).then_some(names)
}

/// `true` when `path` puts `name` first. A leading `$user` with no schema
/// of its own is skipped, as the server does: that is no fall-through.
fn path_leads_with(path: &str, user: &str, name: &str) -> bool {
    if first_path_entry(path, user).as_deref() == Some(name) {
        return true;
    }
    let rest = path.trim_start();
    let rest = rest
        .strip_prefix("\"$user\"")
        .or_else(|| rest.strip_prefix("$user"));
    rest.and_then(|r| r.trim_start().strip_prefix(','))
        .and_then(|r| first_path_entry(r, user))
        .as_deref()
        == Some(name)
}

/// The schema a `search_path` setting names first, unquoted; `"$user"` is
/// `user`.
fn first_path_entry(path: &str, user: &str) -> Option<String> {
    let path = path.trim_start();
    let entry = if let Some(rest) = path.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        loop {
            match chars.next()? {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    out.push('"');
                }
                '"' => break,
                c => out.push(c),
            }
        }
        out
    } else {
        let raw = path.split(',').next()?.trim();
        if raw.is_empty() {
            return None;
        }
        raw.to_lowercase()
    };
    Some(if entry == "$user" {
        user.to_owned()
    } else {
        entry
    })
}

#[cfg(test)]
#[cfg(feature = "tenancy")]
mod tests {
    use super::*;

    /// The refusal points at a docs heading that exists.
    #[test]
    fn rule_changed_names_a_real_docs_section() {
        let msg = SchemaAliasError::RuleChanged {
            logical: "dw".into(),
            claimed: "a".into(),
            now: "b".into(),
        }
        .to_string();
        let link = msg.rsplit_once("docs/").expect("a docs link").1;
        let (page, anchor) = link
            .trim_end_matches(')')
            .split_once('#')
            .expect("an anchor");
        let docs = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/");
        let text = std::fs::read_to_string(format!("{docs}{page}")).expect("the docs page");
        let found = text.lines().filter_map(|l| l.strip_prefix("## ")).any(|h| {
            h.to_lowercase().replace(' ', "-") == anchor && msg.contains(&format!("\"{h}\""))
        });
        assert!(
            found,
            "no `## ` heading in docs/{page} for `#{anchor}`: {msg}"
        );
    }

    fn rule(on: NoTenant) -> SchemaAliasRule {
        SchemaAliasRule::new(
            r"^(?P<prefix>app_[0-9a-f]{12})_web$",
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
        let n = rule(NoTenant::Error).resolve("app_0123456789ab_web");
        assert_eq!(n.physical("data_warehouse").unwrap(), "app_0123456789ab_dw");
        assert_eq!(n.physical("entity_config").unwrap(), "app_0123456789ab_ec");
        assert_eq!(n.tenant(), Some("app_0123456789ab_web"));
        assert_eq!(
            n.siblings(),
            vec!["app_0123456789ab_dw", "app_0123456789ab_ec"]
        );
    }

    #[test]
    fn two_tenants_get_two_names() {
        let r = rule(NoTenant::Error);
        let a = r.resolve("app_aaaaaaaaaaaa_web");
        let b = r.resolve("app_bbbbbbbbbbbb_web");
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
        let n = rule(NoTenant::Logical).resolve("app_0123456789ab_web");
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
        // `\u{7b}` is an open brace: a bare one fools brace-counting guards.
        let open = SchemaAliasRule::new(r"^(?P<p>x)$", NoTenant::Error, [("a", "\u{7b}p")]);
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

    /// A sibling the pattern matches could be another tenant's own name: the
    /// tenant `acme_dw` would get `acme`'s sibling as its own database.
    #[test]
    fn a_sibling_the_pattern_matches_is_refused() {
        let r = SchemaAliasRule::new(
            r"tenant_(?P<s>[a-z0-9_]+)",
            NoTenant::Error,
            [("dw", "tenant_{s}_dw"), ("own", "tenant_{s}")],
        )
        .unwrap();
        let n = r.resolve("tenant_acme");
        assert!(
            matches!(n.physical("dw"), Err(SchemaAliasError::Collision { name, .. })
                if name == "tenant_acme_dw"),
            "{n:?}"
        );
        assert!(n.siblings().is_empty());
        // Before any check: what a new tenant's own name must not be.
        assert_eq!(r.rendered_siblings("tenant_acme"), ["tenant_acme_dw"]);
        assert!(r.rendered_siblings("other").is_empty());
        // The tenant's own name is no sibling.
        let own =
            SchemaAliasRule::new(r"t_(?P<s>[a-z]+)", NoTenant::Error, [("own", "t_{s}")]).unwrap();
        assert_eq!(own.resolve("t_a").physical("own").unwrap(), "t_a");
    }

    /// `{a}{b}` renders `xy_z` for `x`,`y_z` and for `xy`,`_z`.
    #[test]
    fn adjacent_captures_are_refused() {
        let e = SchemaAliasRule::new(
            r"t_(?P<a>[a-z_]+)-(?P<b>[a-z_]+)",
            NoTenant::Error,
            [("dw", "w_{a}{b}")],
        )
        .unwrap_err();
        assert!(
            matches!(&e, SchemaAliasError::BadTemplate { logical, .. } if logical == "dw"),
            "{e:?}"
        );
        SchemaAliasRule::new(
            r"t_(?P<a>[a-z]+)-(?P<b>[a-z]+)",
            NoTenant::Error,
            [("dw", "w_{a}_{b}")],
        )
        .unwrap();
    }

    #[test]
    fn a_fixed_template_maps_to_itself() {
        let r = SchemaAliasRule::new(r"^(?P<p>.*)_web$", NoTenant::Error, [("shared", "shared")])
            .unwrap();
        assert_eq!(r.resolve("x_web").physical("shared").unwrap(), "shared");
    }

    /// A shared name every tenant is granted, or a rendered sibling, is never
    /// a name the server or the framework keeps; a shared name is one
    /// a migrate run can make and grant.
    #[test]
    fn a_reserved_sibling_name_is_refused() {
        for name in ["public", "sys", "information_schema", "pg_catalog"] {
            let e = SchemaAliasRule::new(r"^(?P<p>t[0-9]+)_web$", NoTenant::Error, [("x", name)])
                .unwrap_err();
            assert_eq!(
                e,
                SchemaAliasError::Reserved { name: name.into() },
                "{name}"
            );
        }
        let upper = SchemaAliasRule::new(r"^(?P<p>t[0-9]+)_web$", NoTenant::Error, [("x", "Ref")])
            .unwrap_err();
        assert!(
            matches!(upper, SchemaAliasError::BadSiblingName { .. }),
            "{upper:?}"
        );
        let r = SchemaAliasRule::new(r"^(?P<p>[A-Za-z_]+)_web$", NoTenant::Error, [("x", "{p}")])
            .unwrap();
        // MySQL may fold `SYS` to `sys`.
        for tenant in ["public_web", "SYS_web"] {
            let e = r
                .resolve(tenant)
                .physical("x")
                .map(str::to_owned)
                .unwrap_err();
            assert!(
                matches!(e, SchemaAliasError::Reserved { .. }),
                "{tenant}: {e:?}"
            );
        }
        assert_eq!(r.resolve("acme_web").physical("x").unwrap(), "acme");
    }

    #[test]
    fn a_full_names_cache_drops_one_entry() {
        let mut cache = std::collections::HashMap::new();
        for n in ["a", "b", "c"] {
            insert_capped(&mut cache, 3, n, &SchemaNames::logical());
        }
        insert_capped(&mut cache, 3, "d", &SchemaNames::logical());
        assert_eq!(cache.len(), 3);
        assert!(cache.contains_key("d"));
        insert_capped(&mut cache, 3, "d", &SchemaNames::logical());
        assert_eq!(cache.len(), 3, "a hit drops nothing");
    }

    #[test]
    fn an_identifier_is_at_most_63_bytes() {
        assert!(check_identifier(&"a".repeat(63), "name").is_ok());
        assert!(check_identifier(&"a".repeat(64), "name").is_err());
        assert!(check_identifier("1a", "name").is_err());
    }

    fn warehouse(no_tenant: NoTenant) -> SchemaAliasRule {
        SchemaAliasRule::new(
            r"^(?P<prefix>app_[0-9a-f]{12})_web$",
            no_tenant,
            [("warehouse", "{prefix}_dw")],
        )
        .unwrap()
    }

    #[test]
    fn two_tenants_render_their_own_names() {
        let r = warehouse(NoTenant::Error);
        let a = r.resolve("app_aaaaaaaaaaaa_web");
        let b = r.resolve("app_bbbbbbbbbbbb_web");
        assert_eq!(a.physical("warehouse").unwrap(), "app_aaaaaaaaaaaa_dw");
        assert_eq!(b.physical("warehouse").unwrap(), "app_bbbbbbbbbbbb_dw");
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
    fn the_pattern_matches_the_whole_name_only() {
        let r = SchemaAliasRule::new(
            r"(?P<prefix>app_[0-9a-f]{12})_web",
            NoTenant::Error,
            [("warehouse", "{prefix}_dw")],
        )
        .unwrap();
        assert_eq!(
            r.resolve("app_0123456789ab_web")
                .physical("warehouse")
                .unwrap(),
            "app_0123456789ab_dw"
        );
        for partial in [
            "xapp_0123456789ab_web",
            "app_0123456789ab_web_old",
            "app_0123456789ab_web\n",
        ] {
            assert!(!r.matches(partial), "{partial:?}");
            assert!(
                matches!(
                    r.resolve(partial).physical("warehouse"),
                    Err(SchemaAliasError::NoMatch { pattern, .. })
                        if pattern == r"(?P<prefix>app_[0-9a-f]{12})_web"
                ),
                "{partial:?}"
            );
        }
        // An alternation is anchored as a whole, not only its first branch.
        let alt =
            SchemaAliasRule::new(r"a_(?P<p>x)|b_(?P<q>y)", NoTenant::Error, [("w", "w")]).unwrap();
        assert!(!alt.matches("a_xb_y"));
        assert!(alt.matches("b_y"));
    }

    #[test]
    fn a_template_must_use_every_capture() {
        let e = SchemaAliasRule::new(
            r"t_(?P<region>[a-z]+)_(?P<id>[0-9]+)",
            NoTenant::Error,
            [("warehouse", "{region}_dw")],
        )
        .unwrap_err();
        assert!(
            matches!(&e, SchemaAliasError::UnusedCapture { logical, capture }
                if logical == "warehouse" && capture == "id"),
            "{e:?}"
        );
        let both = SchemaAliasRule::new(
            r"t_(?P<region>[a-z]+)_(?P<id>[0-9]+)",
            NoTenant::Error,
            [("warehouse", "{region}_{id}_dw")],
        )
        .unwrap();
        let (a, b) = (both.resolve("t_eu_1"), both.resolve("t_eu_2"));
        assert_ne!(
            a.physical("warehouse").unwrap(),
            b.physical("warehouse").unwrap()
        );
    }

    #[test]
    fn an_empty_capture_is_refused() {
        let r = SchemaAliasRule::new(
            r"(?P<region>[a-z]*)_(?P<id>[0-9]+)_web",
            NoTenant::Error,
            [("warehouse", "w{region}_{id}")],
        )
        .unwrap();
        assert_eq!(
            r.resolve("eu_1_web").physical("warehouse").unwrap(),
            "weu_1"
        );
        let empty = r.resolve("_1_web");
        assert!(
            matches!(empty.physical("warehouse"),
                Err(SchemaAliasError::EmptyCapture { tenant, capture })
                    if tenant == "_1_web" && capture == "region"),
            "{empty:?}"
        );
        // An optional group that did not take part is empty too.
        let optional = SchemaAliasRule::new(
            r"t(?P<a>x)?_(?P<b>[0-9]+)",
            NoTenant::Error,
            [("warehouse", "w{a}_{b}")],
        )
        .unwrap();
        assert!(matches!(
            optional.resolve("t_7").physical("warehouse"),
            Err(SchemaAliasError::EmptyCapture { capture, .. }) if capture == "a"
        ));
    }

    #[test]
    fn a_name_the_pattern_matches_is_refused_as_key_or_shared_name() {
        let key = SchemaAliasRule::new(
            r"(?P<p>[a-z]+)_web",
            NoTenant::Logical,
            [("main_web", "{p}_dw")],
        )
        .unwrap_err();
        assert!(
            matches!(&key, SchemaAliasError::Collision { name, .. } if name == "main_web"),
            "{key:?}"
        );
        // With "error" a logical name is never used as a database name.
        SchemaAliasRule::new(
            r"(?P<p>[a-z]+)_web",
            NoTenant::Error,
            [("main_web", "{p}_dw")],
        )
        .unwrap();
        let shared = SchemaAliasRule::new(
            r"(?P<p>[a-z]+)_web",
            NoTenant::Error,
            [("lookup", "acme_web")],
        )
        .unwrap_err();
        assert!(
            matches!(&shared, SchemaAliasError::Collision { name, .. } if name == "acme_web"),
            "{shared:?}"
        );
    }

    #[test]
    fn a_second_install_is_refused() {
        let _rule = super::test_rule::LOCK.blocking_lock();
        uninstall_for_tests();
        install_schema_aliases(warehouse(NoTenant::Error)).unwrap();
        let again = install_schema_aliases(warehouse(NoTenant::Logical)).unwrap_err();
        assert_eq!(again, SchemaAliasError::AlreadyInstalled);
        assert!(
            schema_alias_rule().is_some_and(|r| r.no_tenant == NoTenant::Error),
            "the first rule stays"
        );
        uninstall_for_tests();
    }

    #[test]
    fn one_table_takes_one_schema() {
        use crate::core::ModelSchema;
        let model = |name, table, schema| {
            let mut s = ModelSchema::new(name, table);
            s.table_schema = schema;
            s
        };
        let facts = model("Fact", "facts", Some("warehouse"));
        let same = model("FactView", "facts", Some("warehouse"));
        let notes = model("Note", "notes", None);
        one_schema_per_table([&facts, &same, &notes]).unwrap();
        for other in [
            model("FactLocal", "facts", None),
            model("FactDw", "facts", Some("dw")),
        ] {
            let e = one_schema_per_table([&facts, &notes, &other]).unwrap_err();
            assert!(
                matches!(&e, SchemaAliasError::TwoSchemas { table, .. } if table == "facts"),
                "{e:?}"
            );
        }
    }

    #[test]
    fn the_raw_helper_passes_logical_names_through() {
        assert_eq!(
            tenant_schema("warehouse", &SchemaNames::logical()).unwrap(),
            "warehouse"
        );
    }
}

/// The process-wide rule for lib tests: one at a time, removed on drop.
#[cfg(all(test, feature = "tenancy"))]
pub(crate) mod test_rule {
    /// Held by every lib test that installs the process-wide rule.
    pub(crate) static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Holds the lock while a rule is installed.
    pub(crate) struct Installed(#[allow(dead_code)] tokio::sync::MutexGuard<'static, ()>);

    impl Drop for Installed {
        fn drop(&mut self) {
            super::uninstall_for_tests();
        }
    }

    /// `^(?P<prefix>app_[0-9a-f]{12})_web$`, `warehouse = "{prefix}_dw"`.
    pub(crate) async fn warehouse(no_tenant: super::NoTenant) -> Installed {
        install(
            super::SchemaAliasRule::new(
                r"^(?P<prefix>app_[0-9a-f]{12})_web$",
                no_tenant,
                [("warehouse", "{prefix}_dw")],
            )
            .expect("rule"),
        )
        .await
    }

    /// Install `rule` while the lock is held.
    pub(crate) async fn install(rule: super::SchemaAliasRule) -> Installed {
        let guard = LOCK.lock().await;
        super::uninstall_for_tests();
        super::install_schema_aliases(rule).expect("install");
        Installed(guard)
    }
}

/// Names follow the connection: tags, the request seed, the scope rule.
#[cfg(all(test, feature = "tenancy"))]
mod connection_names {
    use super::test_rule::warehouse;
    use super::*;
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    use crate::sql::{PoolRole, TenantPlace};

    const A: &str = "app_aaaaaaaaaaaa_web";
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    const B: &str = "app_bbbbbbbbbbbb_web";

    fn dw(n: &SchemaNames) -> Result<&str, SchemaAliasError> {
        n.physical("warehouse")
    }

    /// A lazy pool on `db`, tagged as tenant `tenant` when given.
    #[cfg(feature = "mysql")]
    fn mysql(db: &str, role: Option<PoolRole>) -> Pool {
        let pool = Pool::Mysql(
            crate::sql::MySqlPool::connect_lazy(&format!("mysql://u@127.0.0.1:1/{db}")).unwrap(),
        );
        if let Some(r) = role {
            pool.tag(r);
        }
        pool
    }

    #[cfg(feature = "mysql")]
    fn tenant(db: &str) -> Option<PoolRole> {
        Some(PoolRole::Tenant(TenantPlace::Database(db.to_owned())))
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn a_schema_tenant_on_the_registry_database_names_its_schema() {
        let _r = warehouse(NoTenant::Error).await;
        let pg = |schema: &str| {
            let p = Pool::Postgres(
                crate::sql::PgPool::connect_lazy("postgres://u@127.0.0.1:1/registry").unwrap(),
            );
            p.tag(PoolRole::Tenant(TenantPlace::Schema(schema.to_owned())));
            p
        };
        assert_eq!(dw(&for_pool(&pg(A))).unwrap(), "app_aaaaaaaaaaaa_dw");
        assert_eq!(dw(&for_pool(&pg(B))).unwrap(), "app_bbbbbbbbbbbb_dw");
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn only_a_tagged_tenant_pool_gets_tenant_names() {
        let _r = warehouse(NoTenant::Logical).await;
        assert_eq!(
            dw(&for_pool(&mysql(A, tenant(A)))).unwrap(),
            "app_aaaaaaaaaaaa_dw"
        );
        // The registry, or a pool opened by hand: `no_tenant`.
        assert_eq!(
            dw(&for_pool(&mysql(A, Some(PoolRole::Registry)))).unwrap(),
            "warehouse"
        );
        assert_eq!(dw(&for_pool(&mysql("reg", None))).unwrap(), "warehouse");
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn an_off_pattern_tenant_is_refused_even_under_logical() {
        let _r = warehouse(NoTenant::Logical).await;
        let legacy = mysql("legacy", tenant("legacy"));
        assert!(
            matches!(
                dw(&for_pool(&legacy)),
                Err(SchemaAliasError::NoMatch { tenant, .. }) if tenant == "legacy"
            ),
            "an off-pattern tenant read the shared logical database"
        );
    }

    /// A pool opened by hand on a tenant's database or schema has no tag:
    /// refused, never the `no_tenant` names.
    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn an_untagged_pool_on_a_tenants_place_is_refused() {
        let _r = warehouse(NoTenant::Logical).await;
        assert!(
            matches!(
                dw(&for_pool(&mysql(A, None))),
                Err(SchemaAliasError::Unsupported { .. })
            ),
            "an untagged pool on a tenant's database took the no_tenant names"
        );
        #[cfg(feature = "postgres")]
        {
            let pg = |schema: Option<&str>| {
                let mut o: sqlx::postgres::PgConnectOptions =
                    "postgres://u@127.0.0.1:1/registry".parse().unwrap();
                if let Some(s) = schema {
                    o = o.options([("search_path", s)]);
                }
                Pool::Postgres(crate::sql::PgPool::connect_lazy_with(o))
            };
            assert!(dw(&for_pool(&pg(Some(A)))).is_err());
            assert_eq!(dw(&for_pool(&pg(Some("public")))).unwrap(), "warehouse");
            assert_eq!(dw(&for_pool(&pg(None))).unwrap(), "warehouse");
        }
    }

    /// A bare connection reports its place: the registry's gets `no_tenant`,
    /// an off-pattern one is refused even under `logical`.
    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn a_bare_connections_place_is_the_registry_or_a_tenant() {
        let _r = warehouse(NoTenant::Logical).await;
        note_registry(&mysql("alias_reg", None));
        assert_eq!(dw(&names_for_place("alias_reg")).unwrap(), "warehouse");
        assert!(
            matches!(
                dw(&names_for_place("legacy")),
                Err(SchemaAliasError::NoMatch { .. })
            ),
            "an off-pattern schema on a bare connection read the shared one"
        );
        assert_eq!(dw(&names_for_place(A)).unwrap(), "app_aaaaaaaaaaaa_dw");
    }

    /// Every boot path, the manage verbs and migrate-all included, refuses
    /// a registry whose name the pattern matches, before any query.
    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn a_registry_the_pattern_matches_is_refused_on_every_path() {
        use crate::tenancy::{TenancyError, TenantPools};
        let _r = warehouse(NoTenant::Logical).await;
        let url = format!("mysql://u@127.0.0.1:1/{A}");
        let pools =
            TenantPools::<sqlx::MySql>::new(crate::sql::MySqlPool::connect_lazy(&url).unwrap());
        let refused = |e: &TenancyError| {
            matches!(e, TenancyError::SchemaAlias(SchemaAliasError::Collision { name, .. })
                if name == A)
        };
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let args = vec!["list-tenants".to_owned()];
        let e = crate::tenancy::manage::run_with_writer(&pools, &url, dir.path(), args, &mut out)
            .await
            .unwrap_err();
        assert!(refused(&e), "{e:?}");
        let opts = crate::tenancy::MigrateOptions::new().registry_url(&url);
        let e = crate::tenancy::migrate_tenants(&pools, dir.path(), opts)
            .await
            .unwrap_err();
        assert!(refused(&e), "{e:?}");
        let off = crate::sql::MySqlPool::connect_lazy("mysql://u@127.0.0.1:1/registry").unwrap();
        crate::tenancy::boot_checks(&TenantPools::<sqlx::MySql>::new(off))
            .await
            .expect("a registry off the pattern");
    }

    #[tokio::test]
    async fn a_bare_statement_with_no_scope_is_refused() {
        let _r = warehouse(NoTenant::Logical).await;
        assert!(
            matches!(
                dw(&current_names()),
                Err(SchemaAliasError::Unsupported { .. })
            ),
            "a bare connection outside any scope took the no_tenant names"
        );
        let names = SchemaNames::mapped(A, [("warehouse", "app_aaaaaaaaaaaa_dw")]).unwrap();
        let inside = with_schema_names(names, async { current_names() }).await;
        assert_eq!(dw(&inside).unwrap(), "app_aaaaaaaaaaaa_dw");
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn the_request_seed_names_the_dispatched_tenant_only() {
        let _r = warehouse(NoTenant::Error).await;
        let cell = |db: &str| {
            let c = Arc::new(tokio::sync::OnceCell::new());
            c.set(mysql(db, tenant(db))).unwrap();
            c
        };
        let a = cell(A);
        // Another tenant's pool keeps its own names; bare ones stay the seed's.
        let (other, names) = request_scope(Seed::Tenant(Arc::clone(&a)), async {
            (for_pool(&mysql(B, tenant(B))), current_names())
        })
        .await;
        assert_eq!(dw(&other).unwrap(), "app_bbbbbbbbbbbb_dw");
        assert_eq!(dw(&names).unwrap(), "app_aaaaaaaaaaaa_dw");
        // A schema tenant's seed is its schema, with no pool behind it.
        let schema = request_scope(Seed::Schema(B.to_owned()), async { current_names() }).await;
        assert_eq!(dw(&schema).unwrap(), "app_bbbbbbbbbbbb_dw");
        // The same seed again keeps it; another tenant's refuses both.
        let (same, second) = request_scope(Seed::Tenant(Arc::clone(&a)), async {
            let same = request_scope(Seed::Tenant(Arc::clone(&a)), async { current_names() }).await;
            let second = request_scope(Seed::Tenant(cell(B)), async { current_names() }).await;
            (same, second)
        })
        .await;
        assert_eq!(dw(&same).unwrap(), "app_aaaaaaaaaaaa_dw");
        assert!(dw(&second).is_err(), "the second tenant's seed was taken");
        // A tenant whose pool was not looked up yet is refused, not guessed.
        let pending = request_scope(Seed::Tenant(Arc::default()), async { current_names() }).await;
        assert!(dw(&pending).is_err());
        // No tenant dispatched: `no_tenant`.
        let none = request_scope(Seed::NoTenant, async { current_names() }).await;
        assert!(matches!(dw(&none), Err(SchemaAliasError::NoTenant { .. })));
    }

    /// `on_commit` and `outside_atomic` carry the request's names.
    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn deferred_work_keeps_the_request_tenant() {
        let _r = warehouse(NoTenant::Error).await;
        let a = Arc::new(tokio::sync::OnceCell::new());
        a.set(mysql(A, tenant(A))).unwrap();
        let captured = request_scope(Seed::Tenant(a), async {
            crate::core::task_context::Inherited::capture()
        })
        .await;
        let names = tokio::spawn(captured.scope(async { current_names() }))
            .await
            .unwrap();
        assert_eq!(dw(&names).unwrap(), "app_aaaaaaaaaaaa_dw");
    }

    /// The default `"$user", public` on a login with no schema of its own
    /// is on `public`; a missing tenant schema still falls through.
    #[test]
    fn a_missing_user_schema_is_skipped_as_the_server_does() {
        assert!(path_leads_with("\"$user\", public", "bob", "public"));
        assert!(path_leads_with("$user, public", "bob", "public"));
        assert!(path_leads_with("\"$user\", public", "bob", "bob"));
        assert!(!path_leads_with("\"acme\", public", "bob", "public"));
    }

    #[test]
    fn the_first_search_path_entry_is_read_as_the_server_does() {
        assert_eq!(
            first_path_entry("acme, public", "u").as_deref(),
            Some("acme")
        );
        assert_eq!(first_path_entry("Acme", "u").as_deref(), Some("acme"));
        assert_eq!(
            first_path_entry("\"My \"\"S\"\"\", public", "u").as_deref(),
            Some("My \"S\"")
        );
        assert_eq!(
            first_path_entry("\"$user\", public", "bob").as_deref(),
            Some("bob")
        );
        assert_eq!(first_path_entry("", "u"), None);
    }
}

/// The strict resolver takes a map key or the tenant's own name, nothing else.
#[cfg(all(test, feature = "tenancy"))]
mod strict_names {
    use super::*;
    #[cfg(feature = "mysql")]
    use crate::sql::{PoolRole, TenantPlace};

    #[cfg(feature = "mysql")]
    fn mysql(db: &str, role: Option<PoolRole>) -> Pool {
        let pool = Pool::Mysql(
            crate::sql::MySqlPool::connect_lazy(&format!("mysql://u@127.0.0.1:1/{db}")).unwrap(),
        );
        if let Some(r) = role {
            pool.tag(r);
        }
        pool
    }

    #[cfg(feature = "mysql")]
    fn tenant(db: &str) -> Option<PoolRole> {
        Some(PoolRole::Tenant(TenantPlace::Database(db.to_owned())))
    }

    #[cfg(feature = "mysql")]
    fn not_own(r: Result<String, SchemaAliasError>) -> bool {
        matches!(r, Err(SchemaAliasError::NotOwn { .. }))
    }

    #[test]
    fn quotes_dots_and_backticks_are_refused() {
        let names = SchemaNames::mapped("t1_web", [("dw", "t1_dw")]).unwrap();
        for bad in [
            "t1_web.x",
            "t1`dw",
            "t1\"dw",
            "t1'dw",
            "t1 dw",
            "",
            &"a".repeat(64),
        ] {
            assert!(
                matches!(
                    tenant_schema_strict(bad, &names),
                    Err(SchemaAliasError::InvalidName { .. })
                ),
                "{bad:?} passed"
            );
        }
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn a_name_outside_the_map_and_the_tenant_is_refused() {
        const A: &str = "app_aaaaaaaaaaaa_web";
        let _r = test_rule::install(
            SchemaAliasRule::new(
                r"^(?P<prefix>app_[0-9a-f]{12})_web$",
                NoTenant::Logical,
                [("warehouse", "{prefix}_dw"), ("lookup", "shared_lookup")],
            )
            .unwrap(),
        )
        .await;
        let pool = mysql(A, tenant(A));
        assert_eq!(
            tenant_schema_strict("warehouse", &pool).unwrap(),
            "app_aaaaaaaaaaaa_dw"
        );
        assert_eq!(
            tenant_schema_strict("lookup", &pool).unwrap(),
            "shared_lookup"
        );
        assert_eq!(tenant_schema_strict(A, &pool).unwrap(), A);
        assert_eq!(
            tenant_schema_strict("app_aaaaaaaaaaaa_dw", &pool).unwrap(),
            "app_aaaaaaaaaaaa_dw"
        );
        for other in [
            "app_bbbbbbbbbbbb_web",
            "app_bbbbbbbbbbbb_dw",
            "shared_lookup",
            "mysql",
        ] {
            assert!(
                not_own(tenant_schema_strict(other, &pool)),
                "{other} passed"
            );
        }
        assert_eq!(tenant_databases(&pool).unwrap(), [A, "app_aaaaaaaaaaaa_dw"]);
        assert_eq!(pool.own_name().as_deref(), Some(A));
        // The registry names no tenant, whatever `no_tenant` says.
        let registry = mysql("reg", Some(PoolRole::Registry));
        assert_eq!(tenant_schema("warehouse", &registry).unwrap(), "warehouse");
        assert!(matches!(
            tenant_schema_strict("warehouse", &registry),
            Err(SchemaAliasError::Unsupported { .. })
        ));
        assert!(tenant_databases(&registry).is_err());
        // An off-pattern tenant keeps its refusal.
        let legacy = mysql("legacy", tenant("legacy"));
        assert!(matches!(
            tenant_schema_strict("legacy", &legacy),
            Err(SchemaAliasError::NoMatch { .. })
        ));
    }

    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn with_no_rule_only_the_tagged_name_passes() {
        let _lock = test_rule::LOCK.lock().await;
        uninstall_for_tests();
        let pool = mysql("app_t1", tenant("app_t1"));
        assert_eq!(tenant_schema_strict("app_t1", &pool).unwrap(), "app_t1");
        for other in ["app_t2", "warehouse"] {
            assert!(
                not_own(tenant_schema_strict(other, &pool)),
                "{other} passed"
            );
        }
        assert_eq!(tenant_databases(&pool).unwrap(), ["app_t1"]);
        let untagged = mysql("app_t1", None);
        assert!(matches!(
            tenant_schema_strict("app_t1", &untagged),
            Err(SchemaAliasError::Unsupported { .. })
        ));
        assert!(matches!(
            tenant_schema_strict("app_t1", &CurrentTask),
            Err(SchemaAliasError::Unsupported { .. })
        ));
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_is_unsupported_with_or_without_a_rule() {
        let pool = Pool::Sqlite(crate::sql::SqlitePool::connect_lazy("sqlite::memory:").unwrap());
        let check = |pool: &Pool| {
            for r in [
                tenant_schema_strict("t1", pool).map(|_| ()),
                tenant_databases(pool).map(|_| ()),
            ] {
                assert!(
                    matches!(&r, Err(SchemaAliasError::Unsupported { reason, .. }) if reason.contains("SQLite")),
                    "{r:?}"
                );
            }
        };
        {
            let _lock = test_rule::LOCK.lock().await;
            uninstall_for_tests();
            check(&pool);
        }
        let _r = test_rule::warehouse(NoTenant::Logical).await;
        check(&pool);
    }
}
