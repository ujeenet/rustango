//! Login names and passwords, derived from config only: every process
//! derives the same ones and nothing is stored.

use crate::auth::signed_cookie::{SessionSecret, SessionSecretError};
use crate::core::tenant::Org;
use crate::env;
pub use crate::sql::server::LoginScope;
use crate::sql::server::{Login, LoginPassword};
use std::fmt;

use super::LoginError;

/// Env var holding the base64 key (32+ bytes) tenant login passwords derive from.
/// Required on the prod tier; dev keeps one in `./var/.rustango_tenant_role.key`.
pub const ROLE_SECRET_ENV: &str = "RUSTANGO_TENANT_ROLE_SECRET";

/// The secret [`ROLE_SECRET_ENV`] held before a rotation. Pools still log in
/// with it until `ensure-tenant-roles` moves the logins to the new one.
pub const ROLE_SECRET_PREVIOUS_ENV: &str = "RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS";

const ROLE_KEY_PATH: &str = "./var/.rustango_tenant_role.key";
/// Frozen: changing it changes every tenant login's password.
pub(crate) const PASSWORD_TAG: &[u8] = b"rustango.tenant-role.v1";
const HINT: &str = "generate one with: openssl rand -base64 32";

/// `Org.login_generation`: bumped to rotate one tenant's password alone.
/// At most `i32::MAX`, the column's range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub struct LoginGeneration(u32);

impl LoginGeneration {
    /// Today's derivation; every tenant starts here.
    pub const ZERO: Self = Self(0);

    /// `None` above `i32::MAX`, which the column cannot store.
    #[must_use]
    pub fn new(generation: u32) -> Option<Self> {
        i32::try_from(generation).ok().map(|_| Self(generation))
    }

    #[must_use]
    pub fn get(self) -> u32 {
        self.0
    }

    /// The generation after this one, as `org` stores it.
    ///
    /// # Errors
    /// [`LoginError::GenerationExhausted`] at `i32::MAX`.
    pub fn next(self, org: &Org) -> Result<Self, LoginError> {
        self.0
            .checked_add(1)
            .and_then(Self::new)
            .ok_or_else(|| LoginError::GenerationExhausted {
                slug: org.slug.clone(),
            })
    }

    /// `org`'s generation; a negative stored value is refused, never wrapped.
    ///
    /// # Errors
    /// [`LoginError::BadGeneration`].
    pub fn of(org: &Org) -> Result<Self, LoginError> {
        u32::try_from(org.login_generation)
            .map(Self)
            .map_err(|_| LoginError::BadGeneration {
                slug: org.slug.clone(),
                value: org.login_generation,
            })
    }
}

/// Why the login secret could not be read. Carries its fix.
#[derive(Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SecretError {
    /// Unset on the prod tier.
    #[error(
        "{ROLE_SECRET_ENV} is not set: tenant logins derive their passwords from it ({HINT}); \
         or turn off TenantPoolsConfig::schema_tenant_roles and put a user in each database \
         tenant's URL"
    )]
    Missing,
    #[error("{var} is {problem}; {HINT}")]
    #[non_exhaustive]
    Unusable {
        var: &'static str,
        problem: SecretProblem,
    },
}

/// The text too: a `main` that returns the error prints its `Debug`, and
/// `Missing` alone names no setting.
impl fmt::Debug for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variant = match self {
            Self::Missing => "Missing",
            Self::Unusable { .. } => "Unusable",
        };
        write!(f, "{variant}: {self}")
    }
}

/// What is wrong with a set secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SecretProblem {
    #[error("not valid base64")]
    NotBase64,
    #[error("{bytes} bytes once decoded; it needs 32")]
    TooShort { bytes: usize },
    /// The dev key file could not be read or written.
    #[error("not readable from {ROLE_KEY_PATH} ({kind})")]
    KeyFile { kind: std::io::ErrorKind },
}

/// Derives each tenant's login from the current secret, and the previous
/// one during a rotation. Pure: no pool, no I/O after construction.
#[derive(Clone)]
pub struct LoginDeriver {
    current: SessionSecret,
    previous: Option<SessionSecret>,
}

impl fmt::Debug for LoginDeriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginDeriver")
            .field("previous", &self.previous.is_some())
            .finish_non_exhaustive()
    }
}

impl LoginDeriver {
    #[must_use]
    pub fn new(current: SessionSecret, previous: Option<SessionSecret>) -> Self {
        Self { current, previous }
    }

    /// [`ROLE_SECRET_ENV`], else the dev key file; plus [`ROLE_SECRET_PREVIOUS_ENV`].
    ///
    /// # Errors
    /// [`SecretError`] naming the variable and its fix.
    pub fn from_env() -> Result<Self, SecretError> {
        // Blank counts as not set, as for every other key.
        let current = match env::non_blank(ROLE_SECRET_ENV) {
            Some(raw) => parse_secret(ROLE_SECRET_ENV, &raw)?,
            None if env::is_prod_tier(&env::tier_from_env()) => return Err(SecretError::Missing),
            None => crate::private_file::load_or_create_key_file(
                std::path::Path::new(ROLE_KEY_PATH),
                "tenant role secret",
                ROLE_SECRET_ENV,
            )
            .map(SessionSecret::from_bytes)
            .map_err(|e| SecretError::Unusable {
                var: ROLE_SECRET_ENV,
                problem: SecretProblem::KeyFile { kind: e.kind() },
            })?,
        };
        let previous = env::non_blank(ROLE_SECRET_PREVIOUS_ENV)
            .map(|raw| parse_secret(ROLE_SECRET_PREVIOUS_ENV, &raw))
            .transpose()?;
        Ok(Self { current, previous })
    }

    /// What a start on the prod tier refuses about the secrets. Reads the
    /// environment only: no key file is read or made.
    pub(crate) fn prod_problem() -> Option<SecretError> {
        let Some(current) = env::non_blank(ROLE_SECRET_ENV) else {
            return Some(SecretError::Missing);
        };
        let previous = env::non_blank(ROLE_SECRET_PREVIOUS_ENV);
        parse_secret(ROLE_SECRET_ENV, &current)
            .err()
            .or_else(|| previous.and_then(|raw| parse_secret(ROLE_SECRET_PREVIOUS_ENV, &raw).err()))
    }

    /// The login of `scope` at `generation`, with both passwords.
    #[must_use]
    pub fn login_for(&self, scope: &LoginScope, generation: LoginGeneration) -> TenantLogin {
        let name = scope.login_name();
        TenantLogin {
            current: password(&self.current, name.as_str(), generation),
            previous: self
                .previous
                .as_ref()
                .map(|p| password(p, name.as_str(), generation)),
            login: Login::new(name),
        }
    }
}

/// HMAC of the name; generation 0 keeps the input every schema role had.
fn password(secret: &SessionSecret, name: &str, generation: LoginGeneration) -> LoginPassword {
    use base64::Engine as _;
    let input = match generation.0 {
        0 => name.to_owned(),
        g => format!("{name}\0g{g}"),
    };
    let mac = crate::auth::signed_cookie::sign_tagged(secret, PASSWORD_TAG, input.as_bytes());
    let text = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac);
    LoginPassword::new(text).expect("43 base64 characters")
}

fn parse_secret(var: &'static str, raw: &str) -> Result<SessionSecret, SecretError> {
    SessionSecret::from_b64(raw).map_err(|e| SecretError::Unusable {
        var,
        problem: match e {
            SessionSecretError::TooShort { actual } => SecretProblem::TooShort { bytes: actual },
            _ => SecretProblem::NotBase64,
        },
    })
}

/// A tenant's login and its derived passwords. `Debug` never shows them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TenantLogin {
    login: Login,
    current: LoginPassword,
    previous: Option<LoginPassword>,
}

impl TenantLogin {
    #[must_use]
    pub fn login(&self) -> &Login {
        &self.login
    }

    /// The password under the current secret.
    #[must_use]
    pub fn current(&self) -> &LoginPassword {
        &self.current
    }

    /// The password under the previous secret, during a rotation.
    #[must_use]
    pub fn previous(&self) -> Option<&LoginPassword> {
        self.previous.as_ref()
    }

    pub(crate) fn name(&self) -> &str {
        self.login.name().as_str()
    }

    /// This login on the previous secret's password, for the fallback.
    pub(crate) fn on_previous(&self) -> Option<Self> {
        self.previous.clone().map(|current| Self {
            login: self.login.clone(),
            current,
            previous: None,
        })
    }

    /// `password` is one this login derives, under either secret.
    /// Constant time: the URL's password is compared to both.
    pub(crate) fn accepts(&self, password: &str) -> bool {
        let same = |p: &LoginPassword| {
            crate::crypto::internal::constant_time_compare(
                p.expose().as_bytes(),
                password.as_bytes(),
            )
        };
        same(&self.current) | self.previous.as_ref().is_some_and(same)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `main` prints the `Debug` form: it names the setting and its fix.
    #[test]
    fn the_debug_form_says_which_secret_is_missing() {
        let e = crate::tenancy::TenancyError::from(LoginError::from(SecretError::Missing));
        let shown = format!("Error: {e:?}");
        assert!(shown.contains(ROLE_SECRET_ENV), "{shown}");
        assert!(shown.contains("openssl rand -base64 32"), "{shown}");
    }
    use crate::sql::server::{DbIdent, ServerHost};
    use crate::sql::DialectKind;

    fn deriver(previous: Option<u8>) -> LoginDeriver {
        LoginDeriver::new(
            SessionSecret::from_bytes(vec![7; 32]),
            previous.map(|b| SessionSecret::from_bytes(vec![b; 32])),
        )
    }

    fn schema(db: &str, s: &str) -> LoginScope {
        LoginScope::schema(db, s).unwrap()
    }

    fn on(host: &str, name: &str) -> LoginScope {
        LoginScope::database(
            ServerHost::new(host, 3306).unwrap(),
            DbIdent::new(name, DialectKind::Mysql).unwrap(),
        )
    }

    fn database(name: &str) -> LoginScope {
        on("db1", name)
    }

    fn role(secret: u8, database: &str) -> TenantLogin {
        LoginDeriver::new(SessionSecret::from_bytes(vec![secret; 32]), None)
            .login_for(&schema(database, "acme"), LoginGeneration::ZERO)
    }

    /// A blank line in an env file is not a bad secret.
    #[test]
    fn a_blank_secret_is_not_set() {
        let mut g = crate::error::test_env::lock();
        g.set("RUSTANGO_ENV", "prod");
        g.set(ROLE_SECRET_ENV, " ");
        let blank = LoginDeriver::from_env();
        g.set(
            ROLE_SECRET_ENV,
            "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWY=",
        );
        g.set(ROLE_SECRET_PREVIOUS_ENV, "");
        let no_previous = LoginDeriver::from_env();
        for name in ["RUSTANGO_ENV", ROLE_SECRET_ENV, ROLE_SECRET_PREVIOUS_ENV] {
            g.remove(name);
        }
        assert!(matches!(blank, Err(SecretError::Missing)));
        assert!(no_previous.is_ok());
    }

    #[test]
    fn names_differ_by_database_and_never_show_the_password() {
        let a = role(7, "app");
        assert_eq!(a.name(), role(7, "app").name());
        assert_ne!(a.name(), role(7, "other").name());
        assert_ne!(a.name(), "acme");
        assert!(!format!("{a:?}").contains(a.current().expose()));
        let other = role(8, "app");
        assert_eq!(a.name(), other.name());
        assert_ne!(a.current(), other.current());
    }

    /// Values from an independent HMAC-SHA256 and the base commit's
    /// `TenantRole::derive`: generation 0 renames and re-keys nothing.
    #[test]
    fn generation_zero_is_todays_schema_role() {
        let l = deriver(None).login_for(&schema("app", "acme"), LoginGeneration::ZERO);
        assert_eq!(l.name(), "rgo_t_ecd244303144e7e088e3e4de");
        assert_eq!(
            l.current().expose(),
            "662drqSA6h9ZkasSCTc_Rb4n6xYN8bAONiE9FwZKTxM"
        );
        assert_eq!(l.login().host(), "%");
        assert!(l.previous().is_none());
        assert_eq!(PASSWORD_TAG, b"rustango.tenant-role.v1");
    }

    #[test]
    fn scope_goldens() {
        assert_eq!(
            schema("app", "acme").login_name().as_str(),
            "rgo_t_ecd244303144e7e088e3e4de"
        );
        assert_eq!(
            database("acme").login_name().as_str(),
            "rgo_t_d4d9a9c1afbac94ed10d8c8a"
        );
        let l = deriver(None).login_for(&database("acme"), LoginGeneration::ZERO);
        assert_eq!(
            l.current().expose(),
            "6rzoAhdmHNUu7FQicWf0Et3d-pct4t2lklOWz1i2pj0"
        );
    }

    /// Tenants on two servers with the same database name are two logins.
    #[test]
    fn the_same_database_on_two_servers_is_two_logins() {
        assert_ne!(on("db1", "app").login_name(), on("db2", "app").login_name());
        assert_eq!(on("DB1", "app").login_name(), on("db1", "app").login_name());
        assert_ne!(
            LoginScope::database(
                ServerHost::new("db1", 3307).unwrap(),
                DbIdent::new("app", DialectKind::Mysql).unwrap()
            )
            .login_name(),
            on("db1", "app").login_name()
        );
    }

    /// Hashing `db\0<name>` would give the schema scope `{db, <name>}`.
    #[test]
    fn database_scope_never_equals_a_schema_scope() {
        assert_ne!(
            database("acme").login_name(),
            schema("db", "acme").login_name()
        );
        assert_eq!(
            schema("db", "acme").login_name().as_str(),
            "rgo_t_834d5ba1753aec488fd24fd7"
        );
        // A NUL could rebuild the database tag inside a schema scope.
        assert!(LoginScope::schema("", "database\0acme").is_err());
        assert!(LoginScope::schema("\0database", "acme").is_err());
        assert!(LoginScope::schema("app", "").is_err());
    }

    #[test]
    fn a_generation_changes_the_password_only() {
        let d = deriver(None);
        let zero = d.login_for(&schema("app", "acme"), LoginGeneration::ZERO);
        let one = d.login_for(&schema("app", "acme"), LoginGeneration::new(1).unwrap());
        assert_eq!(zero.login(), one.login());
        assert_eq!(
            one.current().expose(),
            "7XEnSRUcKTJbr4g7AGGfuQuDNtNZPmCqlsnMWDReyuY"
        );
        assert_ne!(
            one.current(),
            d.login_for(&schema("app", "acme"), LoginGeneration::new(2).unwrap())
                .current()
        );
    }

    #[test]
    fn the_previous_secret_derives_the_fallback() {
        let l = deriver(Some(8)).login_for(&schema("app", "acme"), LoginGeneration::ZERO);
        let prev = l.previous().expect("previous secret set").clone();
        assert_ne!(&prev, l.current());
        assert!(l.accepts(prev.expose()) && l.accepts(l.current().expose()));
        assert!(!l.accepts(&crate::testkit::secrets::password("wrong")));
        let fallback = l.on_previous().unwrap();
        assert_eq!(fallback.current(), &prev);
        assert_eq!(fallback.login(), l.login());
        let shown = format!("{l:?} {:?}", deriver(Some(8)));
        assert!(!shown.contains(l.current().expose()) && !shown.contains(prev.expose()));
    }

    #[test]
    fn a_negative_generation_is_refused() {
        let mut org = Org::new("acme");
        assert_eq!(LoginGeneration::of(&org).unwrap(), LoginGeneration::ZERO);
        org.login_generation = 3;
        assert_eq!(LoginGeneration::of(&org).unwrap().get(), 3);
        let max = LoginGeneration::of(&Org {
            login_generation: i32::MAX,
            ..org.clone()
        })
        .unwrap();
        assert!(matches!(
            max.next(&org),
            Err(LoginError::GenerationExhausted { .. })
        ));
        assert_eq!(LoginGeneration::ZERO.next(&org).unwrap().get(), 1);
        assert!(LoginGeneration::new(u32::MAX).is_none());
        org.login_generation = -1;
        assert!(matches!(
            LoginGeneration::of(&org),
            Err(LoginError::BadGeneration { value: -1, .. })
        ));
    }
}
