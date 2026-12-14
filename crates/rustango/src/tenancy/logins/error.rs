//! Tenant login errors; each says what to run or change.

use crate::sql::server::{InvalidName, LoginName};

use super::SecretError;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LoginError {
    /// No admin connection can manage this tenant's login.
    #[error(
        "tenant `{slug}` has no saved server to manage its login: add one with \
         `add-db-server`, then run `ensure-tenant-roles --tenant {slug}`"
    )]
    NoAdmin { slug: String },

    /// The admin login lacks rights the operation needs.
    #[error("{}", .0.refusal("the admin login"))]
    AdminLacks(Box<crate::tenancy::rights::RightsReport>),

    /// The step that hands `role`'s objects over was refused (raised by that
    /// step, not by SQLSTATE: Postgres reuses 42501).
    #[error(
        "the admin login cannot act for role `{role}` to hand over its objects: as a \
         superuser run `GRANT \"{role}\" TO <admin> WITH INHERIT TRUE, SET TRUE`, then run \
         the adopt again"
    )]
    CannotSetRole { role: LoginName },

    #[error(transparent)]
    Secret(#[from] SecretError),

    /// Database mode: the derived login does not exist yet.
    #[error(
        "tenant `{slug}`'s login does not exist yet: run `ensure-tenant-roles --tenant {slug}`"
    )]
    NotEnsured { slug: String },

    /// The URL logs in as another tenant's login.
    #[error(
        "tenant `{slug}`'s URL logs in as `{login}`, a login rustango derives for another \
         tenant: put this tenant's own URL back, or drop the user from it so its own login is used"
    )]
    ForeignLogin { slug: String, login: String },

    /// The URL names this tenant's login with a password not derived for it.
    #[error(
        "tenant `{slug}`'s URL logs in as its own login `{login}` with a password that is not \
         the derived one: drop the password from the URL"
    )]
    WrongPassword { slug: String, login: LoginName },

    /// The server refuses the login itself (pg_hba, NOLOGIN, a missing
    /// role under trust/peer auth, MySQL host).
    #[error(
        "login `{login}` may not connect: let it through pg_hba.conf like the registry \
         login and check it exists with LOGIN (`ensure-tenant-roles` makes it), or check \
         its account host (MySQL)"
    )]
    LoginRefused { login: LoginName },

    /// The server refused the derived password, as after a secret change.
    #[error(
        "login `{login}` refused its derived password: run `ensure-tenant-roles` after \
         changing {}, and keep the old value in {} until it has run",
        super::ROLE_SECRET_ENV,
        super::ROLE_SECRET_PREVIOUS_ENV
    )]
    SecretMismatch { login: LoginName },

    /// Grants beyond the plan.
    #[error(
        "login `{login}` holds rights beyond its plan ({}): revoke them with: {}",
        .extra.join(", "),
        .fix_sql.join("; ")
    )]
    ExtraRights {
        login: LoginName,
        extra: Vec<String>,
        fix_sql: Vec<String>,
    },

    /// Grants the plan needs and the login lacks.
    #[error(
        "login `{login}` lacks {}: run `ensure-tenant-roles`, or grant them with: {}",
        .missing.join(", "),
        .fix_sql.join("; ")
    )]
    MissingRights {
        login: LoginName,
        missing: Vec<String>,
        fix_sql: Vec<String>,
    },

    /// A secret reference cannot be rewritten in place.
    #[error(
        "tenant `{slug}`'s URL is a secret reference, which adopt cannot rewrite: point the \
         reference at a URL without user and password, then run the adopt again"
    )]
    UrlIsReference { slug: String },

    /// Rebuilding an object under its new definer failed part way.
    #[error(
        "could not rebuild `{object}` under the tenant's login; its original SQL is in the \
         run record: run the adopt again to finish or restore it"
    )]
    DefinerRebuild {
        object: String,
        original_sql: String,
    },

    /// Objects still name the login as definer; dropping it would orphan them.
    #[error(
        "login `{login}` still defines {}: rebuild them with `ensure-tenant-roles --adopt` \
         before the login is dropped",
        .objects.join(", ")
    )]
    DefinerRemains {
        login: LoginName,
        objects: Vec<String>,
    },

    /// MySQL 1419: binary logging is on and function creators are not trusted.
    #[error(
        "MySQL refuses triggers and functions from a login without SUPER while binary logging \
         is on: run `SET PERSIST log_bin_trust_function_creators = ON` (or set it in the \
         parameter group), then run the adopt again"
    )]
    UntrustedFunctionCreators,

    /// A negative `login_generation`.
    #[error(
        "tenant `{slug}` has login_generation {value}: set it back to the last value \
         `ensure-tenant-roles` stored (0 if it was never rotated)"
    )]
    BadGeneration { slug: String, value: i32 },

    /// `login_generation` is at its largest value.
    #[error(
        "tenant `{slug}`'s login_generation cannot go higher: set it back to 0 after \
         changing {}, then run `ensure-tenant-roles --rotate`",
        super::ROLE_SECRET_ENV
    )]
    GenerationExhausted { slug: String },

    /// Not a tenant URL a login can be read from.
    #[error("a tenant URL is not usable: {0}")]
    BadUrl(#[from] super::UrlProblem),

    /// A database or schema no tenant login may be derived for.
    #[error(transparent)]
    Name(#[from] InvalidName),

    /// Driver failures; never carries SQL text.
    #[error(transparent)]
    Exec(#[from] crate::sql::ExecError),

    /// SQLite: each tenant is a file, with no login to manage.
    #[error(
        "SQLite tenants have no logins: each tenant is its own file, so set its file \
         permissions instead"
    )]
    FileOnly,

    /// Another process holds this login's lock past the wait.
    #[error(
        "another process is setting up login `{login}`: run `ensure-tenant-roles` again \
         once it has finished"
    )]
    LockBusy { login: LoginName },

    /// A step the server refused. Carries the driver's code only: login
    /// statements hold passwords.
    #[error(
        "could not {step} for a tenant login{}: grant the admin login what \
         `ensure-tenant-roles --check` lists, then run it again",
        .code.as_deref().map(|c| format!(" (server code {c})")).unwrap_or_default()
    )]
    Step {
        step: LoginStep,
        code: Option<String>,
    },
}

/// The login step a [`LoginError::Step`] failed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoginStep {
    Connect,
    Lock,
    CreateLogin,
    SetPassword,
    LoginOptions,
    Grant,
    Revoke,
    ReadCatalog,
    DropOwned,
    DropLogin,
    DiscardOldPassword,
}

impl std::fmt::Display for LoginStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Connect => "connect",
            Self::Lock => "take the login lock",
            Self::CreateLogin => "create the login",
            Self::SetPassword => "set the password",
            Self::LoginOptions => "set the login options",
            Self::Grant => "grant the plan",
            Self::Revoke => "revoke grants",
            Self::ReadCatalog => "read the grant catalogs",
            Self::DropOwned => "drop what the login owns",
            Self::DropLogin => "drop the login",
            Self::DiscardOldPassword => "discard the old password",
        })
    }
}

impl LoginError {
    /// `e` at `step`, keeping only the driver's code.
    pub(crate) fn at(step: LoginStep, e: &crate::sql::ExecError) -> Self {
        Self::Step {
            step,
            code: driver_code(e),
        }
    }
}

/// The SQLSTATE (MySQL: the error number) of a driver error.
fn driver_code(e: &crate::sql::ExecError) -> Option<String> {
    let crate::sql::ExecError::Driver(crate::sql::sqlx::Error::Database(db)) = e else {
        return None;
    };
    #[cfg(feature = "mysql")]
    if let Some(my) = db.try_downcast_ref::<crate::sql::sqlx::mysql::MySqlDatabaseError>() {
        return Some(my.number().to_string());
    }
    db.code().map(std::borrow::Cow::into_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_names_its_fix() {
        let login = LoginName::new("rgo_t_x").unwrap();
        let cases = [
            LoginError::NoAdmin { slug: "a".into() },
            LoginError::CannotSetRole {
                role: login.clone(),
            },
            LoginError::Secret(SecretError::Missing),
            LoginError::NotEnsured { slug: "a".into() },
            LoginError::ForeignLogin {
                slug: "a".into(),
                login: "rgo_t_y".into(),
            },
            LoginError::WrongPassword {
                slug: "a".into(),
                login: login.clone(),
            },
            LoginError::LoginRefused {
                login: login.clone(),
            },
            LoginError::SecretMismatch {
                login: login.clone(),
            },
            LoginError::ExtraRights {
                login: login.clone(),
                extra: vec!["CREATE".into()],
                fix_sql: vec!["REVOKE …".into()],
            },
            LoginError::MissingRights {
                login: login.clone(),
                missing: vec!["SELECT".into()],
                fix_sql: vec!["GRANT …".into()],
            },
            LoginError::UrlIsReference { slug: "a".into() },
            LoginError::DefinerRebuild {
                object: "v".into(),
                original_sql: "CREATE VIEW secret_body".into(),
            },
            LoginError::DefinerRemains {
                login,
                objects: vec!["v".into()],
            },
            LoginError::UntrustedFunctionCreators,
            LoginError::BadGeneration {
                slug: "a".into(),
                value: -1,
            },
            LoginError::GenerationExhausted { slug: "a".into() },
            LoginError::BadUrl(super::super::UrlProblem::Ambiguous),
            LoginError::BadUrl(super::super::UrlProblem::NotAServer),
            LoginError::BadUrl(super::super::UrlProblem::NoHost),
            LoginError::BadUrl(super::super::UrlProblem::RoutingKey { key: "user".into() }),
            LoginError::FileOnly,
            LoginError::LockBusy {
                login: LoginName::new("rgo_t_x").unwrap(),
            },
            LoginError::Step {
                step: LoginStep::SetPassword,
                code: Some("1045".into()),
            },
        ];
        let verbs = [
            "run", "add", "put", "drop", "let", "revoke", "grant", "set", "percent", "rebuild",
            "generate", "point", "resolve", "put", "drop",
        ];
        for e in cases {
            let text = e.to_string().to_lowercase();
            assert!(verbs.iter().any(|v| text.contains(v)), "no fix in: {text}");
            assert!(!text.contains("secret_body"), "{text}");
        }
    }
}

#[cfg(test)]
mod step_tests {
    use super::*;

    /// Login statements hold passwords: a failed one keeps only its code.
    #[test]
    fn a_failed_step_never_shows_the_driver_text() {
        let e = crate::sql::ExecError::Driver(crate::sql::sqlx::Error::Protocol(
            "near IDENTIFIED BY 's3cret-pass'".into(),
        ));
        let text = LoginError::at(LoginStep::SetPassword, &e).to_string();
        assert!(!text.contains("s3cret"), "{text}");
        assert!(text.contains("set the password"), "{text}");
    }
}
